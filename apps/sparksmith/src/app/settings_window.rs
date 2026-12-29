//! Settings (⌘, / Ctrl+, and the File menu): the Keyboard section. It
//! changes the effective keymap (`crate::commands::Registry`) the palette,
//! the shortcuts sheet, tooltips, tool cards, the key dispatcher and the
//! reveal overlays all read, and the key-reveal options. Changes apply at
//! once and are kept per user (`sparksmith_io::settings::KeyboardSettings`).
//! The Production section's "Require a reason to waive errors" sets the
//! engine's `require_waiver_reason` (kept in `UserSettings`). The Rules
//! section's "Default fab profile" is the profile library entry a new
//! board starts with (`UserSettings::default_rule_profile`); with none, a
//! new board starts with the shipped `defaults/new-project.json`'s. Its
//! "Impedance tolerance" checks impedance targets whose net class states
//! none (`UserSettings::impedance_tolerance`, else the shipped
//! `defaults/settings.json`) and is set on the engine at once.
//!
//! A key is recorded by clicking its cap and pressing the new chord (Esc
//! cancels). A chord another command already takes where both apply (the
//! registry's context and shadow rules) is not taken silently: the row
//! names that command and offers Swap or Cancel.
use crate::commands::{Chord, Command, Context, Registry};
use crate::keymap::Unapplied;
use crate::kit;
use crate::lighting::StudioBackdrop;
use crate::online_library::AccountAction;
use crate::pcb_renderer::StudioPreset;
use sparksmith_io::settings::{HOLD_MS_RANGE, InterfaceSettings, RevealSettings, ThemePreference};
use sparksmith_ui::chat_cards::{ChipTone, chip};
use sparksmith_ui::theme::{self, Tokens};
use sparksmith_ui::ui_kit::{self, Button, settings_search, type_face};

#[path = "settings_cards.rs"]
pub(super) mod settings_cards;

use settings_cards as sc;

// Retain reference to `help_sheet::setting` without editing `help_sheet.rs`
// (outside Track 1 ownership); Settings rows register F1 help via
// `help_sheet::region` directly.
const _: fn(&mut egui::Ui, &str, &str, fn(&mut egui::Ui)) = super::help_sheet::setting;

const MAX_FILTER: usize = 128;

/// Category rail group heading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsGroup {
    Design,
    Services,
    App,
}

impl SettingsGroup {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Design => "DESIGN",
            Self::Services => "SERVICES",
            Self::App => "APP",
        }
    }
}

/// Top-level pages in the Settings category rail.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum SettingsPage {
    #[default]
    RulesFab,
    Routing,
    Production,
    UnitsLists,
    Ai,
    AccountLibraries,
    Plugins,
    NetworkAdvanced,
    Interface,
    Keyboard,
    Updates,
    About,
}

impl SettingsPage {
    pub(crate) const ALL: [Self; 12] = [
        Self::RulesFab,
        Self::Routing,
        Self::Production,
        Self::UnitsLists,
        Self::Ai,
        Self::AccountLibraries,
        Self::Plugins,
        Self::NetworkAdvanced,
        Self::Interface,
        Self::Keyboard,
        Self::Updates,
        Self::About,
    ];

    pub(crate) const fn group(self) -> SettingsGroup {
        match self {
            Self::RulesFab | Self::Routing | Self::Production | Self::UnitsLists => {
                SettingsGroup::Design
            }
            Self::Ai | Self::AccountLibraries | Self::Plugins | Self::NetworkAdvanced => {
                SettingsGroup::Services
            }
            Self::Interface | Self::Keyboard | Self::Updates | Self::About => SettingsGroup::App,
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::RulesFab => "Rules & fab",
            Self::Routing => "Routing",
            Self::Production => "Production",
            Self::UnitsLists => "Units & lists",
            Self::Ai => "AI",
            Self::AccountLibraries => "Account & libraries",
            Self::Plugins => "Plugins",
            Self::NetworkAdvanced => "Network & advanced",
            Self::Interface => "Interface",
            Self::Keyboard => "Keyboard",
            Self::Updates => "Updates",
            Self::About => "About",
        }
    }
}

/// Deep-linkable Settings sections mapped onto their rail page.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum SettingsSection {
    Rules,
    Routing,
    Production,
    Units,
    Lists,
    Ai,
    Account,
    Libraries,
    Plugins,
    Network,
    Advanced,
    Interface,
    Browser,
    KeyReveal,
    Keyboard,
    Updates,
    About,
}

impl SettingsSection {
    #[allow(dead_code)]
    pub(crate) const fn page(self) -> SettingsPage {
        match self {
            Self::Rules => SettingsPage::RulesFab,
            Self::Routing => SettingsPage::Routing,
            Self::Production => SettingsPage::Production,
            Self::Units | Self::Lists => SettingsPage::UnitsLists,
            Self::Ai => SettingsPage::Ai,
            Self::Account | Self::Libraries => SettingsPage::AccountLibraries,
            Self::Plugins => SettingsPage::Plugins,
            Self::Network | Self::Advanced => SettingsPage::NetworkAdvanced,
            Self::Interface | Self::Browser | Self::KeyReveal => SettingsPage::Interface,
            Self::Keyboard => SettingsPage::Keyboard,
            Self::Updates => SettingsPage::Updates,
            Self::About => SettingsPage::About,
        }
    }
}

/// Indexed setting entry for cross-page live search.
#[derive(Clone, Copy)]
pub(crate) struct SearchEntry {
    pub(crate) page: SettingsPage,
    pub(crate) label: &'static str,
    pub(crate) description: &'static str,
    pub(crate) keywords: &'static [&'static str],
}

pub(crate) const SEARCH_INDEX: &[SearchEntry] = &[
    // DESIGN — Rules & fab
    SearchEntry {
        page: SettingsPage::RulesFab,
        label: "Default fab profile",
        description: "A new board starts with this fab profile",
        keywords: &[
            "rules",
            "fab",
            "drc",
            "profile",
            "manufacturer",
            "jlcpcb",
            "pcbway",
        ],
    },
    SearchEntry {
        page: SettingsPage::RulesFab,
        label: "Impedance tolerance",
        description: "Checks impedance targets whose net class states no tolerance",
        keywords: &[
            "rules",
            "impedance",
            "ohm",
            "differential",
            "controlled",
            "signal",
        ],
    },
    // DESIGN — Routing
    SearchEntry {
        page: SettingsPage::Routing,
        label: "Learned Routing Prior (GPU)",
        description: "SparkRoute uses the GPU model when one is installed",
        keywords: &["routing", "autoroute", "gpu", "prior", "sparkroute", "ml"],
    },
    SearchEntry {
        page: SettingsPage::Routing,
        label: "Prior strength",
        description: "Blending weight of the learned prior during autorouting",
        keywords: &["routing", "autoroute", "strength", "prior"],
    },
    SearchEntry {
        page: SettingsPage::Routing,
        label: "Model folder",
        description: "Folder containing model.json for the learned routing prior",
        keywords: &["routing", "model.json", "folder", "weights", "browse"],
    },
    // DESIGN — Production
    SearchEntry {
        page: SettingsPage::Production,
        label: "Require a reason to waive errors",
        description: "Every waived DRC or ERC error must record a justification before export",
        keywords: &["production", "waiver", "drc", "erc", "sign-off", "export"],
    },
    SearchEntry {
        page: SettingsPage::Production,
        label: "Production package formats",
        description: "Gerber X2, Excellon, IPC-2581, BOM, and Pick & Place defaults",
        keywords: &[
            "production",
            "ipc-2581",
            "gerber",
            "bom",
            "pick and place",
            "fab",
        ],
    },
    SearchEntry {
        page: SettingsPage::Production,
        label: "Multi-variant outputs",
        description: "Per-variant assembly and BOM exports",
        keywords: &["production", "variant", "multi-variant", "assembly", "dnp"],
    },
    // DESIGN — Units & lists
    SearchEntry {
        page: SettingsPage::UnitsLists,
        label: "Lengths",
        description: "Lengths display in millimetres; type in or mil units directly in fields",
        keywords: &["units", "mm", "millimetres", "inch", "mil", "dimensions"],
    },
    SearchEntry {
        page: SettingsPage::UnitsLists,
        label: "Rows",
        description: "Row density (Compact or Comfortable) in lists and the Browser",
        keywords: &["lists", "density", "compact", "comfortable", "rows"],
    },
    SearchEntry {
        page: SettingsPage::UnitsLists,
        label: "Motion",
        description: "Reduce list and transition animations",
        keywords: &["lists", "reduced motion", "animation", "accessibility"],
    },
    // SERVICES — AI
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Provider",
        description: "Sparksmith account, Anthropic, OpenAI, or a local model server",
        keywords: &[
            "ai",
            "connection",
            "anthropic",
            "openai",
            "ollama",
            "lm studio",
            "sparksmith",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Balance",
        description: "Prepaid AI credit on your Sparksmith account",
        keywords: &["ai", "credit", "balance", "eur", "billing", "sparksmith"],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "This month",
        description: "AI credit used during the current billing month",
        keywords: &["ai", "usage", "spend", "month", "credit"],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "AI mode",
        description: "EU Sovereign, EU Hybrid, or Frontier processing mode",
        keywords: &[
            "ai",
            "privacy",
            "sovereign",
            "eu sovereign",
            "eu hybrid",
            "frontier",
            "gdpr",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "API key",
        description: "Stored in the system keychain, never in project files",
        keywords: &[
            "ai",
            "key",
            "secret",
            "keychain",
            "token",
            "anthropic",
            "openai",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Model",
        description: "Model id used by the chat and board workflows",
        keywords: &["ai", "model", "claude", "gpt", "qwen"],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Default mode",
        description: "Guided stops for review after each stage; Full auto runs end-to-end",
        keywords: &[
            "ai",
            "guided",
            "full auto",
            "autonomous",
            "checkpoint",
            "behaviour",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Ask before changing the document",
        description: "Each edit the assistant proposes waits for Allow",
        keywords: &[
            "ai",
            "permissions",
            "allow",
            "edits",
            "confirm",
            "behaviour",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Reasoning effort",
        description: "Higher is slower and uses more credit",
        keywords: &[
            "ai",
            "reasoning",
            "thinking",
            "effort",
            "low",
            "medium",
            "high",
        ],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Limit model runs",
        description: "Cap model requests, output tokens, total tokens, and time per run",
        keywords: &["ai", "run limits", "budget", "tokens", "requests"],
    },
    SearchEntry {
        page: SettingsPage::Ai,
        label: "Help improve Sparksmith AI (opt-in, 30-day max retention)",
        description: "Opt-in AI diagnostics and improvement telemetry",
        keywords: &["ai", "telemetry", "diagnostics", "privacy", "nda"],
    },
    // SERVICES — Account & libraries
    SearchEntry {
        page: SettingsPage::AccountLibraries,
        label: "Auto-save designed parts to My Local Library",
        description: "Automatically save newly designed custom parts locally for reuse in future boards",
        keywords: &[
            "libraries",
            "local",
            "auto-save",
            "save",
            "reuse",
            "my local library",
        ],
    },
    SearchEntry {
        page: SettingsPage::AccountLibraries,
        label: "Search the online library",
        description: "Search the online parts registry alongside project and local folders",
        keywords: &["libraries", "online", "registry", "parts", "hub"],
    },
    SearchEntry {
        page: SettingsPage::AccountLibraries,
        label: "Online library",
        description: "Registry URL for online parts and Sparksmith Hub sign-in",
        keywords: &["libraries", "url", "hub", "sign in", "account", "my parts"],
    },
    SearchEntry {
        page: SettingsPage::AccountLibraries,
        label: "X25519 key",
        description: "End-to-end encryption keypair, safe key rotation, and Recovery Key stored in your OS keychain",
        keywords: &[
            "e2ee",
            "recovery key",
            "show recovery key",
            "rotate",
            "encryption",
            "x25519",
            "keychain",
            "account",
        ],
    },
    // SERVICES — Plugins
    SearchEntry {
        page: SettingsPage::Plugins,
        label: "Installed workflows & plugins",
        description: "Shipped and user workflows with per-plugin step and content limits",
        keywords: &[
            "plugins",
            "workflows",
            "part design",
            "kicad",
            "steps",
            "content kept",
        ],
    },
    // SERVICES — Network & advanced
    SearchEntry {
        page: SettingsPage::NetworkAdvanced,
        label: "Online library search",
        description: "Network silence timeout for online library search requests",
        keywords: &["network", "timeout", "wait", "give up", "no limit"],
    },
    SearchEntry {
        page: SettingsPage::NetworkAdvanced,
        label: "Part download",
        description: "Network silence timeout for downloading part packages",
        keywords: &["network", "timeout", "download"],
    },
    SearchEntry {
        page: SettingsPage::NetworkAdvanced,
        label: "External agents",
        description: "Claude Code, Codex, Gemini CLI, and OpenCode agent configurations",
        keywords: &[
            "agents",
            "claude code",
            "codex",
            "gemini",
            "opencode",
            "advanced",
        ],
    },
    SearchEntry {
        page: SettingsPage::NetworkAdvanced,
        label: "Advanced connections",
        description: "Custom model connections, harness profiles, and declared capabilities",
        keywords: &[
            "advanced",
            "connections",
            "harness",
            "context size",
            "custom",
        ],
    },
    // APP — Interface
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Theme",
        description: "Follow the operating system appearance, or force Light or Dark theme",
        keywords: &[
            "interface",
            "theme",
            "appearance",
            "light",
            "dark",
            "system",
            "colour",
            "color",
        ],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Group components by category",
        description: "Organise components under categories in the Browser",
        keywords: &["interface", "browser", "components", "flat", "category"],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "3D studio backdrop",
        description: "Default backdrop and studio floor for the 3D PCB viewport",
        keywords: &[
            "interface",
            "3d",
            "studio",
            "backdrop",
            "dark cad",
            "studio light",
            "studio dark",
        ],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "3D studio lighting",
        description: "Studio IBL lighting rig used in realistic 3D mode",
        keywords: &[
            "interface",
            "3d",
            "studio",
            "lighting",
            "ibl",
            "macro tent",
            "contrast",
            "product",
            "soft",
        ],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Auto-reload linked design",
        description: "Watch linked .solidcraft files on disk and reload geometry changes automatically",
        keywords: &[
            "interface",
            "solidcraft",
            "linked",
            "auto-reload",
            "assembly",
            "watch",
        ],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Hold to show keys",
        description: "Hold command/Ctrl to show the keys of what is on screen",
        keywords: &["interface", "key reveal", "badges", "hold", "shortcuts"],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Hold for",
        description: "Delay in milliseconds before key reveal badges appear",
        keywords: &["interface", "key reveal", "hold_ms", "delay"],
    },
    SearchEntry {
        page: SettingsPage::Interface,
        label: "Key tips",
        description: "Tap Option/Alt for key tips on the ribbon",
        keywords: &["interface", "key reveal", "ribbon", "alt", "option"],
    },
    // APP — Keyboard
    SearchEntry {
        page: SettingsPage::Keyboard,
        label: "Keyboard shortcuts",
        description: "Customise, swap, or reset keyboard bindings across workspaces",
        keywords: &["keyboard", "shortcuts", "keymap", "rebind", "reset all"],
    },
    // APP — Updates
    SearchEntry {
        page: SettingsPage::Updates,
        label: "Check for updates automatically",
        description: "Checks GitHub releases at launch and once a day",
        keywords: &[
            "updates",
            "github",
            "release",
            "check now",
            "version",
            "channel",
            "last checked",
        ],
    },
    // APP — About
    SearchEntry {
        page: SettingsPage::About,
        label: "Version",
        description: "Installed Sparksmith version, website, and open-source licence",
        keywords: &["about", "version", "licence", "license", "agpl", "website"],
    },
];

/// Score a search entry against `query` using `sparksmith_ui::ui_kit::settings_search`.
pub(crate) fn score_search_entry(query: &str, entry: &SearchEntry) -> u32 {
    let q = query.trim();
    if q.is_empty() {
        return 0;
    }
    let single_char = q.chars().count() < 2;
    let score_text = |text: &str| -> u32 {
        if single_char {
            let ql = q.to_lowercase();
            let tl = text.to_lowercase();
            if tl.starts_with(&ql) {
                900
            } else if tl
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.starts_with(&ql))
            {
                700
            } else {
                0
            }
        } else {
            let s = settings_search::score_query(q, text);
            if s > 0 {
                s
            } else if settings_search::matches_query(q, text) {
                550
            } else {
                0
            }
        }
    };
    let mut best = score_text(entry.label).saturating_add(200);
    if score_text(entry.label) == 0 {
        best = 0;
    }
    best = best.max(score_text(entry.page.label()).saturating_add(100).min(
        if score_text(entry.page.label()) == 0 {
            0
        } else {
            u32::MAX
        },
    ));
    best = best.max(score_text(entry.description));
    for kw in entry.keywords {
        best = best.max(score_text(kw));
    }
    best
}

/// Return ranked search matches across all Settings pages for `query`.
pub(crate) fn search_settings(query: &str) -> Vec<&'static SearchEntry> {
    let q = query.trim();
    if q.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(u32, usize, &'static SearchEntry)> = SEARCH_INDEX
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            let score = score_search_entry(q, entry);
            (score > 0).then_some((score, idx, entry))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().map(|(_, _, entry)| entry).collect()
}

/// A recorded chord another command holds, waiting for Swap or Cancel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Pending {
    pub id: String,
    pub chord: Chord,
    pub other: String,
}

/// What the user asked for in the window; the app applies it to its
/// registry ([`apply`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    /// Set the command's key (a recorded chord, or its default for Reset).
    Set(String, Option<Chord>),
    /// Give the command the pending chord and the other command its key.
    Swap,
    ResetAll,
}

pub(crate) struct SettingsWindow {
    open: bool,
    page: SettingsPage,
    search: String,
    /// Last trimmed search query, used to reset `search_show_all_commands` when the query changes.
    last_search: String,
    /// Whether the Keyboard shortcuts search results group shows all matches past the initial 8.
    search_show_all_commands: bool,
    filter: String,
    /// The command whose next key press is recorded.
    recording: Option<String>,
    pending: Option<Pending>,
    /// Contexts whose list shows every row.
    show_all: std::collections::BTreeSet<Context>,
    /// The last refusal, shown once at the top.
    refusal: Option<String>,
    /// The Default fab profile choices, read from the profile library
    /// when the window opens.
    profiles: Option<Vec<(Option<String>, String)>>,
    /// The Lists section's settings: the app sets them before
    /// [`Self::show`] and keeps them when `lists_changed`.
    pub lists: sparksmith_io::settings::ListSettings,
    pub lists_changed: bool,
    /// The Rules section's impedance tolerance, percent, or why it cannot
    /// be read: the app sets it before [`Self::show`] and keeps it when
    /// `impedance_changed`.
    pub impedance_tolerance: Result<f64, String>,
    pub impedance_changed: bool,
    /// A network wait changed this frame.
    pub network_changed: bool,
    /// 3D studio viewport backdrop & lighting defaults (`UserSettings::viewport_3d`).
    pub studio_backdrop: StudioBackdrop,
    pub studio_preset: StudioPreset,
    pub studio_changed: bool,
    /// Linked SolidCraft design auto-reload default (`UserSettings::interface`).
    pub auto_reload_linked_design: bool,
    pub auto_reload_changed: bool,
    /// In-app UI theme preference (`UserSettings::interface`).
    pub theme_preference: ThemePreference,
    pub theme_changed: bool,
    /// The AI section (Settings › AI), read when the window opens.
    pub ai: super::settings_ai::AiPage,
    /// The Libraries section: the app sets it before [`Self::show`] and
    /// applies it when `changed`.
    pub libraries: LibrariesPage,
    /// The Updates section: the app sets it before [`Self::show`] and
    /// applies it after.
    pub updates: UpdatesPage,
    pub routing_prior: RoutingPriorPage,
    /// In-flight background two-phase E2EE key rotation worker (`SYNC-01`).
    e2ee_rotation_job: Option<
        std::sync::mpsc::Receiver<
            Result<super::e2ee_rotation::RotationOutcome, super::e2ee_rotation::RotationError>,
        >,
    >,
}

/// Settings › Routing: the learned routing prior (GPU).
#[derive(Debug)]
pub(crate) struct RoutingPriorPage {
    pub enabled: bool,
    /// The model folder as typed; empty: the default folder.
    pub folder: String,
    /// Prior blending strength (`0.0..=1.0`).
    pub strength: f32,
    /// What the default folder resolves to, for the hint.
    pub default_folder: String,
    /// Whether a model is installed in the folder in use.
    pub installed: bool,
    pub changed: bool,
    /// Pending async folder picker ("Browse…").
    pending_pick: Option<std::sync::mpsc::Receiver<Option<std::path::PathBuf>>>,
}

impl Default for RoutingPriorPage {
    fn default() -> Self {
        Self {
            enabled: false,
            folder: String::new(),
            strength: 1.0,
            default_folder: String::new(),
            installed: false,
            changed: false,
            pending_pick: None,
        }
    }
}

/// Settings › Updates: the automatic check, channel, status, and available update banner.
#[derive(Clone, Debug, Default)]
pub(crate) struct UpdatesPage {
    /// Check for updates automatically.
    pub automatic: bool,
    /// This build checks at all (a release package, or a feed).
    pub can_check: bool,
    /// The last check, or why there is none.
    pub status: String,
    /// Installed version string (e.g. `"0.1.0-beta.2"`).
    pub current_version: String,
    /// Whether this build tracks the pre-release channel.
    pub prerelease_channel: bool,
    /// Relative last-checked timestamp (`"Just now"`, `"12 min ago"`, `"3 hours ago"`, `"Never"`).
    pub last_checked: String,
    /// Offered update version when a newer release is available.
    pub available_version: Option<String>,
    /// Optional publication date (`YYYY-MM-DD`) of the offered update.
    pub available_date: Option<String>,
    /// Whether the offered update is a pre-release.
    pub available_prerelease: bool,
    /// Whether this running copy can install updates in place (false => manual download).
    pub updates_in_place: bool,
    /// The switch changed this frame.
    pub changed: bool,
    /// Check now was pressed this frame.
    pub check_now: bool,
    /// Review & update… was pressed this frame to open the Update window.
    pub open_updater: bool,
}

/// Settings › Libraries: local auto-save preferences and the online parts
/// registry (Sparksmith Hub, enabled by default).
#[derive(Clone, Debug)]
pub(crate) struct LibrariesPage {
    /// Auto-save newly designed custom/device-specific parts to My Local Library.
    pub auto_save_designed_parts: bool,
    /// User toggled the auto-save setting this frame.
    pub auto_save_changed: bool,
    /// The URL as typed; kept while focused.
    pub url: String,
    pub enabled: bool,
    /// Its index, when it can be stopped or read again: in words, and which.
    pub index: Option<(String, AccountAction)>,
    /// How the running registry stands, in words, and whether that is a
    /// problem.
    pub status: Option<(String, bool)>,
    /// Why the typed URL was refused.
    pub error: Option<String>,
    /// Turned on or off, or a URL committed.
    pub changed: bool,
    /// The URL field has focus: the app keeps the typed text.
    pub editing: bool,
    /// The running registry's sign-in; `None` while none runs.
    pub account: Option<crate::online_library::AccountView>,
    /// Whether the registry may be signed in to (HTTPS, or this computer).
    pub may_sign_in: bool,
    /// What the last sign-in or sign-out said, and whether it is a problem.
    pub account_note: Option<(String, bool)>,
    /// What the person asked of the sign-in this frame.
    pub account_action: Option<AccountAction>,
    /// The registry's name and "My parts" while signed in; `None`
    /// otherwise.
    pub my_parts: Option<(String, crate::online_library::MyPartsView)>,
    /// A change to one of the person's parts waiting for their Confirm.
    pub confirm: Option<crate::online_library::PartAction>,
    /// Short fingerprint of the local OS-keychain X25519 E2EE keypair, if set.
    pub e2ee_fingerprint: Option<String>,
    /// Number of archived previous X25519 E2EE keypairs preserved in the OS keychain.
    pub e2ee_archived_count: usize,
    /// Input field for importing a 24-word or `SSK1-...` Recovery Key into the OS keychain.
    pub e2ee_import_input: String,
    /// Status/error message for E2EE key actions.
    pub e2ee_note: Option<(String, bool)>,
    /// User clicked "Initialize E2EE Key…" in Settings › Libraries.
    pub e2ee_init_requested: bool,
    /// User clicked "Import Recovery Key" in Settings › Libraries.
    pub e2ee_import_requested: bool,
    /// User clicked "Show Recovery Key" in Settings › Libraries (`SYNC-03`).
    pub e2ee_show_recovery_requested: bool,
    /// Confirmation modal open for two-phase E2EE key rotation (`SYNC-01`).
    pub e2ee_rotate_confirm_open: bool,
    /// User confirmed "Rotate & Re-wrap Projects" inside the confirmation modal (`SYNC-01`).
    pub e2ee_rotate_confirmed: bool,
    /// Whether a background two-phase E2EE key rotation worker is currently running.
    pub e2ee_rotating: bool,
}

impl Default for LibrariesPage {
    fn default() -> Self {
        Self {
            auto_save_designed_parts: true,
            auto_save_changed: false,
            url: sparksmith_io::settings::DEFAULT_REGISTRY_URL.to_owned(),
            enabled: true,
            index: None,
            status: None,
            error: None,
            changed: false,
            editing: false,
            account: None,
            may_sign_in: false,
            account_note: None,
            account_action: None,
            my_parts: None,
            confirm: None,
            e2ee_fingerprint: None,
            e2ee_archived_count: 0,
            e2ee_import_input: String::new(),
            e2ee_note: None,
            e2ee_init_requested: false,
            e2ee_import_requested: false,
            e2ee_show_recovery_requested: false,
            e2ee_rotate_confirm_open: false,
            e2ee_rotate_confirmed: false,
            e2ee_rotating: false,
        }
    }
}

impl Default for SettingsWindow {
    fn default() -> Self {
        Self {
            open: false,
            page: SettingsPage::default(),
            search: String::new(),
            last_search: String::new(),
            search_show_all_commands: false,
            filter: String::new(),
            recording: None,
            pending: None,
            show_all: Default::default(),
            refusal: None,
            profiles: None,
            lists: Default::default(),
            lists_changed: false,
            impedance_tolerance: Err(String::new()),
            impedance_changed: false,
            network_changed: false,
            studio_backdrop: StudioBackdrop::default(),
            studio_preset: StudioBackdrop::default().default_studio(),
            studio_changed: false,
            auto_reload_linked_design: true,
            auto_reload_changed: false,
            theme_preference: ThemePreference::System,
            theme_changed: false,
            ai: Default::default(),
            libraries: LibrariesPage::default(),
            updates: UpdatesPage::default(),
            routing_prior: RoutingPriorPage::default(),
            e2ee_rotation_job: None,
        }
    }
}

impl SettingsWindow {
    #[cfg(test)]
    pub fn open(&mut self) {
        self.open = true;
    }
    pub fn toggle(&mut self) {
        self.open = !self.open;
        self.profiles = None;
        self.ai.reset();
        if !self.open {
            self.recording = None;
            self.pending = None;
            self.libraries.e2ee_rotate_confirm_open = false;
            self.search.clear();
            self.last_search.clear();
            self.search_show_all_commands = false;
        }
    }
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn close(&mut self) {
        if self.open {
            self.toggle();
        }
    }
    /// Open Settings directly to a mapped rail section (clearing any active search).
    #[allow(dead_code)]
    pub fn open_section(&mut self, section: SettingsSection) {
        self.page = section.page();
        self.search.clear();
        self.last_search.clear();
        self.search_show_all_commands = false;
        if !self.open {
            self.toggle();
        }
    }
    /// Active category rail page.
    #[allow(dead_code)]
    pub fn page(&self) -> SettingsPage {
        self.page
    }
    /// Switch the active category rail page directly.
    #[allow(dead_code)]
    pub fn set_page(&mut self, page: SettingsPage) {
        self.page = page;
        self.search.clear();
    }
    /// Drop an open key-conflict question, leaving both keys as they are.
    pub fn drop_question(&mut self) -> bool {
        self.open && self.pending.take().is_some()
    }
    pub fn is_recording(&self) -> bool {
        self.open && self.recording.is_some()
    }

    #[cfg(test)]
    pub fn record(&mut self, id: &str) {
        self.open = true;
        self.recording = Some(id.to_owned());
    }

    #[cfg(test)]
    pub fn pending(&self) -> Option<&Pending> {
        self.pending.as_ref()
    }

    /// While recording, the frame's first key press is the new chord: every
    /// key event of the frame is taken so no canvas or command acts on it.
    /// Esc alone cancels. Runs before anything else reads keys.
    pub fn capture(&mut self, ctx: &egui::Context) -> Option<(String, Chord)> {
        if !self.is_recording() {
            return None;
        }
        let chord = ctx.input_mut(|i| {
            let first = i.events.iter().find_map(|event| match event {
                egui::Event::Key {
                    key,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } => Some(Chord {
                    key: *key,
                    command: modifiers.command,
                    shift: modifiers.shift,
                    alt: modifiers.alt,
                }),
                _ => None,
            });
            i.events.retain(|e| {
                !matches!(
                    e,
                    egui::Event::Key { .. }
                        | egui::Event::Text(_)
                        | egui::Event::Copy
                        | egui::Event::Cut
                        | egui::Event::Paste(_)
                )
            });
            first
        })?;
        let id = self.recording.take()?;
        (chord != Chord::key(egui::Key::Escape)).then_some((id, chord))
    }

    /// A recorded `chord` for `id`: set at once when free, else held as
    /// [`Pending`] naming the command that has it.
    pub fn recorded(&mut self, registry: &Registry, id: String, chord: Chord) -> Option<KeyAction> {
        self.refusal = None;
        match registry.conflict_for(&id, chord) {
            Some(other) => {
                self.pending = Some(Pending {
                    id,
                    chord,
                    other: other.id.clone(),
                });
                None
            }
            None => Some(KeyAction::Set(id, Some(chord))),
        }
    }

    /// Apply `action` to `registry`; a refusal is shown in the window.
    /// Returns whether the keymap changed.
    pub fn apply(&mut self, registry: &mut Registry, action: KeyAction) -> bool {
        let result = match action {
            KeyAction::Set(id, chord) => match chord.and_then(|c| registry.conflict_for(&id, c)) {
                Some(other) => {
                    // A reset whose default another command took: offer Swap.
                    self.pending = chord.map(|chord| Pending {
                        id: id.clone(),
                        chord,
                        other: other.id.clone(),
                    });
                    return false;
                }
                None => registry.rebind(&id, chord),
            },
            KeyAction::Swap => match self.pending.take() {
                Some(p) => registry.swap(&p.id, p.chord),
                None => return false,
            },
            KeyAction::ResetAll => {
                registry.reset_all();
                Ok(())
            }
        };
        match result {
            Ok(()) => {
                self.refusal = None;
                true
            }
            Err(reason) => {
                self.refusal = Some(reason);
                false
            }
        }
    }

    /// Draw the two-pane Settings window while open. Returns what to do with
    /// the keymap, whether the reveal settings changed, whether the
    /// waiver-reason setting changed and whether the default fab profile
    /// changed.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        registry: &Registry,
        reveal: &mut RevealSettings,
        require_waiver_reason: &mut bool,
        default_profile: &mut Option<String>,
        unapplied: &[Unapplied],
    ) -> (Option<KeyAction>, bool, bool, bool) {
        if !self.open {
            return (None, false, false, false);
        }
        if self.ai.wants_focus() {
            self.page = SettingsPage::Ai;
            self.search.clear();
        }
        let mut action = None;
        let mut reveal_changed = false;
        let mut waiver_changed = false;
        let mut profile_changed = false;
        let profiles = self.profiles.get_or_insert_with(profile_choices).clone();
        // Subtle modal backdrop scrim strictly behind the `Order::Middle`
        // Settings window so underlying canvas copper and CTAs recede cleanly
        // without dimming dialog text contrast (`F20`).
        {
            let scrim = if sparksmith_ui::theme::is_dark() {
                egui::Color32::from_black_alpha(96)
            } else {
                egui::Color32::from_black_alpha(44)
            };
            ctx.layer_painter(egui::LayerId::new(
                egui::Order::Background,
                egui::Id::unique("settings-backdrop-scrim"),
            ))
            .rect_filled(ctx.content_rect(), 0.0, scrim);
        }
        let compact_page = self.search.trim().is_empty()
            && matches!(
                self.page,
                SettingsPage::RulesFab | SettingsPage::Updates | SettingsPage::About
            );
        let closed = ui_kit::Window::new(egui::Id::unique("app-settings"), "settings", "Settings")
            .cards(3.15)
            .show_body(ctx, |ui| {
                super::help_sheet::region(ui, ui.max_rect(), "panel/settings", 2);
                let t = Tokens::get();
                let total_w = ui.available_width().max(320.0);
                // Keep Settings vertically centered below the top application bar
                // (never flush to y=0) and compact on lighter tabs (Rules & fab / Updates / About).
                let max_h = (ui.ctx().content_rect().height()
                    - sparksmith_ui::toolbar::APP_BAR_HEIGHT
                    - t.form_header_height
                    - t.form_footer_height
                    - t.space_24 * 3.0
                    - t.space_12 * 2.0)
                    .max(320.0);
                let target_cap = if compact_page { 600.0_f32 } else { 740.0_f32 };
                let pane_h = max_h.min(target_cap);
                let (full_rect, _) =
                    ui.allocate_exact_size(egui::vec2(total_w, pane_h), egui::Sense::hover());
                let rail_w =
                    (if total_w < 680.0 { 176.0_f32 } else { 210.0_f32 }).min(total_w * 0.36);
                let rail_rect = egui::Rect::from_min_size(full_rect.min, egui::vec2(rail_w, pane_h));
                let body_rect = egui::Rect::from_min_max(
                    egui::pos2(rail_rect.right(), full_rect.top()),
                    full_rect.max,
                );

                // Left rail background + crisp right vertical hairline.
                ui.painter().rect_filled(rail_rect, t.radius_sm, sc::rail_fill(&t));
                ui.painter().line_segment(
                    [rail_rect.right_top(), rail_rect.right_bottom()],
                    egui::Stroke::new(1.0, t.dialog_rule),
                );

                let query = self.search.trim().to_owned();
                if query != self.last_search {
                    self.last_search = query.clone();
                    self.search_show_all_commands = false;
                }
                let setting_hits = if query.is_empty() {
                    Vec::new()
                } else {
                    search_settings(&query)
                };
                let lower_query = query.to_lowercase();
                let command_hits: Vec<&Command> = if query.is_empty() {
                    Vec::new()
                } else {
                    registry
                        .commands()
                        .iter()
                        .filter(|c| Registry::bindable(c) && matches(registry, c, &lower_query))
                        .collect()
                };
                let total_matches = setting_hits.len() + command_hits.len();

                // Render left rail: live search input + DESIGN / SERVICES / APP groups.
                let rail_inner = rail_rect.shrink2(egui::vec2(10.0, 10.0));
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt("settings-left-rail")
                        .max_rect(rail_inner),
                    |ui| {
                        ui.set_clip_rect(ui.clip_rect().intersect(rail_rect));
                        ui.spacing_mut().item_spacing.y = t.space_4;
                        sc::rail_search_input(
                            ui,
                            egui::Id::unique("settings-live-search"),
                            &mut self.search,
                        );
                        ui.add_space(t.space_6);

                        egui::ScrollArea::vertical()
                            .id_salt("settings-rail-scroll")
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = t.space_2;
                                let mut last_group: Option<SettingsGroup> = None;
                                for page in SettingsPage::ALL {
                                    let group = page.group();
                                    if last_group != Some(group) {
                                        if last_group.is_some() {
                                            ui.add_space(t.space_10);
                                        }
                                        let (h_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), 20.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().text(
                                            egui::pos2(h_rect.left() + 8.0, h_rect.center().y),
                                            egui::Align2::LEFT_CENTER,
                                            group.label(),
                                            type_face::semibold(t.font_small),
                                            t.form_dim,
                                        );
                                        last_group = Some(group);
                                    }
                                    let page_hits = if query.is_empty() {
                                        0
                                    } else {
                                        let base =
                                            setting_hits.iter().filter(|m| m.page == page).count();
                                        if page == SettingsPage::Keyboard {
                                            base + command_hits.len()
                                        } else {
                                            base
                                        }
                                    };
                                    let active = query.is_empty() && self.page == page;
                                    let (btn_rect, resp) = ui.allocate_exact_size(
                                        egui::vec2(ui.available_width(), 28.0),
                                        egui::Sense::click(),
                                    );
                                    if active {
                                        ui.painter().rect_filled(
                                            btn_rect,
                                            t.radius_md,
                                            t.selected_bg,
                                        );
                                    } else if resp.hovered() || resp.has_focus() {
                                        ui.painter().rect_filled(btn_rect, t.radius_md, t.hover);
                                    }
                                    let ink = if active {
                                        if theme::is_dark() {
                                            t.selected_ink
                                        } else {
                                            t.form_primary
                                        }
                                    } else if !query.is_empty() && page_hits == 0 {
                                        t.form_dim
                                    } else {
                                        t.form_ink
                                    };
                                    let font = if active {
                                        type_face::semibold(t.font_label)
                                    } else {
                                        egui::FontId::proportional(t.font_label)
                                    };
                                    ui.painter().text(
                                        egui::pos2(btn_rect.left() + 10.0, btn_rect.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        page.label(),
                                        font,
                                        ink,
                                    );
                                    if page_hits > 0 {
                                        ui.painter().text(
                                            egui::pos2(btn_rect.right() - 8.0, btn_rect.center().y),
                                            egui::Align2::RIGHT_CENTER,
                                            format!("{page_hits}"),
                                            egui::FontId::proportional(t.font_small),
                                            t.form_primary,
                                        );
                                    }
                                    if resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                    }
                                    resp.widget_info(|| {
                                        egui::WidgetInfo::selected(
                                            egui::Role::Button,
                                            true,
                                            active,
                                            page.label(),
                                        )
                                    });
                                    if resp.clicked() {
                                        self.page = page;
                                        self.search.clear();
                                    }
                                }
                            });
                    },
                );

                // Render right pane: page title header + scrollable page body or search results.
                let content_inner = egui::Rect::from_min_max(
                    body_rect.min + egui::vec2(18.0, 10.0),
                    body_rect.max - egui::vec2(14.0, 8.0),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .id_salt("settings-right-pane")
                        .max_rect(content_inner),
                    |ui| {
                        ui.set_clip_rect(ui.clip_rect().intersect(body_rect));
                        let heading = if query.is_empty() {
                            self.page.label()
                        } else {
                            "Search results"
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(heading)
                                    .font(type_face::semibold(t.font_page_heading))
                                    .color(t.form_ink),
                            );
                            if !query.is_empty() {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let crumb = format!(
                                            "{total_matches} match{}",
                                            if total_matches == 1 { "" } else { "es" }
                                        );
                                        ui.label(
                                            egui::RichText::new(crumb)
                                                .font(egui::FontId::proportional(t.font_small))
                                                .color(t.form_dim),
                                        );
                                    },
                                );
                            }
                        });
                        ui.add_space(t.space_8);

                        egui::ScrollArea::vertical()
                            .id_salt(("settings-page-body", self.page, !query.is_empty()))
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if !query.is_empty() {
                                    self.show_search_results(
                                        ui,
                                        &query,
                                        &setting_hits,
                                        &command_hits,
                                        registry,
                                    );
                                    return;
                                }
                                match self.page {
                                    SettingsPage::RulesFab => {
                                        profile_changed = self.show_rules_fab(
                                            ui,
                                            default_profile,
                                            &profiles,
                                        );
                                    }
                                    SettingsPage::Routing => {
                                        sc::group_heading(ui, "Learned routing prior");
                                        sc::card(ui, "settings-routing-card", |ui| {
                                            routing_prior_rows(ui, &mut self.routing_prior);
                                        });
                                        sc::footer_note(
                                            ui,
                                            "Auto: SparkRoute uses the model when one is installed. Without a GPU or a model, routing stays classical.",
                                            None,
                                        );
                                    }
                                    SettingsPage::Production => {
                                        waiver_changed =
                                            show_production(ui, require_waiver_reason);
                                    }
                                    SettingsPage::UnitsLists => {
                                        self.lists_changed =
                                            show_units_and_lists(ui, &mut self.lists);
                                    }
                                    SettingsPage::Ai => {
                                        self.ai.ui(ui);
                                    }
                                    SettingsPage::AccountLibraries => {
                                        libraries_rows(ui, &mut self.libraries);
                                    }
                                    SettingsPage::Plugins => {
                                        sc::group_heading(ui, "Installed workflows & plugins");
                                        sc::card(ui, "settings-plugins-card", |ui| {
                                            self.ai.plugins(ui);
                                        });
                                    }
                                    SettingsPage::NetworkAdvanced => {
                                        self.network_changed =
                                            self.ai.network_and_advanced(ui);
                                    }
                                    SettingsPage::Interface => {
                                        reveal_changed = self.show_interface(ui, reveal);
                                    }
                                    SettingsPage::Keyboard => {
                                        action = self.keyboard(ui, registry, unapplied);
                                    }
                                    SettingsPage::Updates => {
                                        updates_rows(ui, &mut self.updates);
                                    }
                                    SettingsPage::About => {
                                        show_about(ui);
                                    }
                                }
                            });
                    },
                );
            });
        if closed {
            self.open = false;
            self.recording = None;
            self.pending = None;
            self.libraries.e2ee_rotate_confirm_open = false;
            self.search.clear();
        } else if self.libraries.e2ee_rotate_confirm_open {
            e2ee_rotate_confirm_modal(ctx, &mut self.libraries);
        }
        (action, reveal_changed, waiver_changed, profile_changed)
    }

    fn show_search_results(
        &mut self,
        ui: &mut egui::Ui,
        query: &str,
        hits: &[&'static SearchEntry],
        command_hits: &[&Command],
        registry: &Registry,
    ) {
        if hits.is_empty() && command_hits.is_empty() {
            sc::card(ui, "settings-search-empty", |ui| {
                sc::setting_row(
                    ui,
                    &format!("No settings match \"{query}\""),
                    "Try a different term such as AI, balance, 3D studio, updates, or keyboard.",
                    None,
                    110.0,
                    |ui| {
                        if ui_kit::button(ui, "Clear search", Button::Normal).clicked() {
                            self.search.clear();
                        }
                    },
                );
            });
            return;
        }
        if !hits.is_empty() {
            sc::group_heading(ui, "Settings");
            sc::card(ui, "settings-search-hits", |ui| {
                for (idx, entry) in hits.iter().enumerate() {
                    if idx > 0 {
                        sc::divider(ui);
                    }
                    let subtitle = format!("{} · {}", entry.page.label(), entry.description);
                    sc::setting_row(ui, entry.label, &subtitle, None, 96.0, |ui| {
                        if ui_kit::button(ui, "Open", Button::Small)
                            .on_hover_text(format!(
                                "Jump to {} › {}",
                                entry.page.label(),
                                entry.label
                            ))
                            .clicked()
                        {
                            self.page = entry.page;
                            self.search.clear();
                            sc::request_reveal(ui.ctx(), entry.label);
                        }
                    });
                }
            });
        }
        if !command_hits.is_empty() {
            const SEARCH_COMMAND_LIMIT: usize = 8;
            let total_commands = command_hits.len();
            let truncated = total_commands > SEARCH_COMMAND_LIMIT && !self.search_show_all_commands;
            let visible = if truncated {
                &command_hits[..SEARCH_COMMAND_LIMIT]
            } else {
                command_hits
            };
            sc::group_heading(ui, "Keyboard shortcuts");
            sc::card(ui, "settings-search-keys", |ui| {
                if total_commands > SEARCH_COMMAND_LIMIT {
                    let status = if truncated {
                        format!("Showing {SEARCH_COMMAND_LIMIT} of {total_commands} commands")
                    } else {
                        format!("Showing all {total_commands} commands")
                    };
                    let btn_label = if truncated { "Show all" } else { "Show fewer" };
                    sc::setting_row(ui, &status, "", None, 110.0, |ui| {
                        if ui_kit::button(ui, btn_label, Button::Small).clicked() {
                            self.search_show_all_commands = !self.search_show_all_commands;
                        }
                    });
                    sc::divider(ui);
                }
                for (idx, cmd) in visible.iter().enumerate() {
                    if idx > 0 {
                        sc::divider(ui);
                    }
                    let shortcut = registry
                        .shortcut(cmd)
                        .unwrap_or_else(|| "Unbound".to_owned());
                    let desc = format!("{} · {}", cmd.context.label(), shortcut);
                    sc::setting_row(ui, &cmd.title, &desc, None, 96.0, |ui| {
                        if ui_kit::button(ui, "Open", Button::Small).clicked() {
                            self.page = SettingsPage::Keyboard;
                            self.filter = cmd.title.clone();
                            self.search.clear();
                            self.last_search.clear();
                            self.search_show_all_commands = false;
                        }
                    });
                }
            });
        }
    }

    fn show_rules_fab(
        &mut self,
        ui: &mut egui::Ui,
        default_profile: &mut Option<String>,
        profiles: &[(Option<String>, String)],
    ) -> bool {
        let mut profile_changed = false;
        sc::group_heading(ui, "Design rules");
        sc::card(ui, "settings-rules-card", |ui| {
            profile_changed = sc::choice_row(
                ui,
                "Default fab profile",
                "A new board starts with this profile; import custom profiles in Design rules",
                Some("setting/default_rule_profile"),
                default_profile,
                profiles,
            );
            sc::divider(ui);
            match &mut self.impedance_tolerance {
                Ok(pct) => {
                    self.impedance_changed = sc::number_row(
                        ui,
                        "Impedance tolerance",
                        "Checks impedance targets whose net class states no tolerance",
                        Some("setting/impedance_tolerance_pct"),
                        pct,
                        "%",
                        sparksmith_core::rules::signal::TOLERANCE_RANGE,
                    );
                }
                Err(reason) => {
                    kit::status(
                        ui,
                        &format!("Impedance tolerance unavailable: {reason}"),
                        kit::Tone::Error,
                    );
                }
            }
        });
        sc::footer_note(
            ui,
            "A net class's own tolerance wins. Hover any setting and press F1 for detailed help.",
            None,
        );
        profile_changed
    }

    fn show_interface(&mut self, ui: &mut egui::Ui, reveal: &mut RevealSettings) -> bool {
        sc::group_heading(ui, "Appearance");
        sc::card(ui, "settings-interface-appearance", |ui| {
            let current = self.theme_preference;
            sc::setting_row(
                ui,
                "Theme",
                "Follow the operating system appearance, or force Light or Dark theme",
                None,
                210.0,
                |ui| {
                    let opts: Vec<(ThemePreference, &str, Option<&str>, bool)> =
                        ThemePreference::ALL
                            .into_iter()
                            .map(|p| (p, p.label(), None, true))
                            .collect();
                    if let Some(picked) =
                        sc::segmented(ui, "settings-interface-theme", current, &opts)
                    {
                        self.theme_preference = picked;
                        self.theme_changed = true;
                    }
                },
            );
        });

        sc::group_heading(ui, "Browser");
        sc::card(ui, "settings-interface-browser", |ui| {
            self.lists_changed |= browser_rows(ui, &mut self.lists);
        });

        sc::group_heading(ui, "3D Studio");
        sc::card(ui, "settings-interface-3d-studio", |ui| {
            let backdrops: Vec<(StudioBackdrop, String)> = StudioBackdrop::ALL
                .into_iter()
                .map(|b| (b, b.label().to_owned()))
                .collect();
            let before_backdrop = self.studio_backdrop;
            if sc::choice_row(
                ui,
                "3D studio backdrop",
                "Default floor and backdrop sweep for the 3D PCB viewport",
                None,
                &mut self.studio_backdrop,
                &backdrops,
            ) && self.studio_backdrop != before_backdrop
            {
                self.studio_changed = true;
            }
            sc::divider(ui);
            let presets: Vec<(StudioPreset, String)> = StudioPreset::ALL
                .into_iter()
                .map(|p| (p, p.label().to_owned()))
                .collect();
            if sc::choice_row(
                ui,
                "3D studio lighting",
                "Studio IBL lighting rig used in realistic 3D mode",
                None,
                &mut self.studio_preset,
                &presets,
            ) {
                self.studio_changed = true;
            }
        });

        sc::group_heading(ui, "Linked SolidCraft designs");
        sc::card(ui, "settings-interface-linked-design", |ui| {
            if sc::toggle_row(
                ui,
                "Auto-reload linked design",
                "Watch linked .solidcraft files on disk and reload geometry changes automatically",
                None,
                &mut self.auto_reload_linked_design,
            ) {
                self.auto_reload_changed = true;
            }
        });

        sc::group_heading(ui, "Key reveal");
        let reveal_changed = sc::card(ui, "settings-interface-reveal", |ui| {
            reveal_rows(ui, reveal)
        });
        sc::footer_note(ui, "Changes apply at once.", None);
        reveal_changed
    }

    fn keyboard(
        &mut self,
        ui: &mut egui::Ui,
        registry: &Registry,
        unapplied: &[Unapplied],
    ) -> Option<KeyAction> {
        let mut action = None;
        for problem in unapplied {
            kit::status(
                ui,
                &format!(
                    "Saved key for {} not applied: {}",
                    problem.binding.command, problem.reason
                ),
                kit::Tone::Warning,
            );
        }
        if let Some(reason) = &self.refusal {
            kit::status(ui, reason, kit::Tone::Error);
        }
        ui.horizontal(|ui| {
            let custom = registry.overrides().len();
            kit::note(
                ui,
                &if custom == 0 {
                    "Default keymap".to_owned()
                } else {
                    format!("{custom} changed")
                },
            );
            if ui_kit::button(ui, "Reset all", Button::Enabled(custom > 0))
                .on_hover_text("Every key back to its default")
                .clicked()
            {
                action = Some(KeyAction::ResetAll);
            }
        });
        kit::filter_field(
            ui,
            egui::Id::unique("settings-keys-filter"),
            &mut self.filter,
            "Filter by name, key or context",
            false,
            MAX_FILTER,
        );
        let filter = self.filter.trim().to_lowercase();
        let mut any = false;
        for context in Context::ALL {
            let rows: Vec<&Command> = registry
                .commands()
                .iter()
                .filter(|c| c.context == context && Registry::bindable(c))
                .filter(|c| matches(registry, c, &filter))
                .collect();
            if rows.is_empty() {
                continue;
            }
            any = true;
            let all = self.show_all.contains(&context) || !filter.is_empty();
            kit::section(
                ui,
                ("settings-keys", context),
                context.label(),
                context == Context::Global || !filter.is_empty(),
                Some(rows.len()),
                |ui| {
                    let max = if all { rows.len() } else { kit::LIST_MAX_ROWS };
                    let shown = kit::list_frame(ui, rows.len(), max, |ui, index| {
                        if let Some(command) = rows.get(index)
                            && let Some(a) = self.row(ui, registry, command)
                        {
                            action = Some(a);
                        }
                    });
                    if shown.show_all {
                        self.show_all.insert(context);
                    }
                },
            );
        }
        if !any {
            kit::status(ui, "No command matches", kit::Tone::Dim);
        }
        action
    }

    /// One command: its name (with a dot when changed), its key cap (click
    /// to record), Reset and Clear; and the Swap or Cancel choice when a
    /// recorded key is taken.
    fn row(
        &mut self,
        ui: &mut egui::Ui,
        registry: &Registry,
        command: &Command,
    ) -> Option<KeyAction> {
        let t = Tokens::get();
        let mut action = None;
        let custom = registry.is_custom(&command.id);
        let row = ui.horizontal(|ui| {
            let name = if custom {
                egui::RichText::new(format!("{} •", command.title)).color(t.accent)
            } else {
                egui::RichText::new(&command.title)
            };
            ui.label(name).on_hover_text(if custom {
                "Changed from the default"
            } else {
                "Default key"
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if custom
                    && ui_kit::button(ui, "Reset", Button::Small)
                        .on_hover_text(match command.chord {
                            Some(chord) => format!("Back to {}", chord.shown()),
                            None => "Back to no key".to_owned(),
                        })
                        .clicked()
                {
                    action = Some(KeyAction::Set(command.id.clone(), command.chord));
                }
                if registry.chord(command).is_some()
                    && ui_kit::button(ui, "Clear", Button::Small)
                        .on_hover_text("No key")
                        .clicked()
                {
                    action = Some(KeyAction::Set(command.id.clone(), None));
                }
                let recording = self.recording.as_deref() == Some(command.id.as_str());
                let key = if recording {
                    "Press a key…".to_owned()
                } else {
                    registry.shortcut(command).unwrap_or_else(|| "—".to_owned())
                };
                let style = if recording {
                    Button::SmallSelected
                } else {
                    Button::Small
                };
                if ui_kit::button(ui, egui::RichText::new(key).monospace(), style)
                    .on_hover_text("Click, then press the new key (Esc cancels)")
                    .clicked()
                {
                    self.pending = None;
                    self.recording = (!recording).then(|| command.id.clone());
                }
            });
        });
        super::help_sheet::region(ui, row.response.rect, &format!("command/{}", command.id), 3);
        if let Some(pending) = self.pending.clone().filter(|p| p.id == command.id) {
            let other = registry
                .get(&pending.other)
                .map_or(pending.other.clone(), |c| {
                    format!("{} ({})", c.title, c.context.label())
                });
            kit::status(
                ui,
                &format!("{} is taken by {other}", pending.chord.shown()),
                kit::Tone::Warning,
            );
            ui.horizontal(|ui| {
                if ui_kit::button(ui, "Swap", Button::Primary)
                    .on_hover_text("Give that command this one's key")
                    .clicked()
                {
                    action = Some(KeyAction::Swap);
                }
                if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                    self.pending = None;
                }
            });
        }
        action
    }
}

fn matches(registry: &Registry, command: &Command, filter: &str) -> bool {
    filter.is_empty()
        || command.title.to_lowercase().contains(filter)
        || command.id.to_lowercase().contains(filter)
        || command.context.label().to_lowercase().contains(filter)
        || registry
            .shortcut(command)
            .is_some_and(|k| k.to_lowercase().contains(filter))
}

/// The reveal options: hold ⌘ for badges (and after how long), tap ⌥ for
/// key tips. Returns whether one changed.
/// Settings › Production: release sign-off and fabrication export defaults.
fn show_production(ui: &mut egui::Ui, require_waiver_reason: &mut bool) -> bool {
    sc::group_heading(ui, "Release & sign-off");
    let waiver_changed = sc::card(ui, "settings-production-waiver", |ui| {
        sc::toggle_row(
            ui,
            "Require a reason to waive errors",
            "Every waived DRC or ERC error must record a justification before export",
            Some("setting/require_waiver_reason"),
            require_waiver_reason,
        )
    });
    sc::group_heading(ui, "Export & fabrication defaults");
    sc::card(ui, "settings-production-defaults", |ui| {
        sc::value_row(
            ui,
            "Production package formats",
            "Generated from Production › Export with fab-ready artwork and assembly files",
            "Gerber X2, Excellon, IPC-2581, BOM, Pick & Place",
        );
        sc::divider(ui);
        sc::value_row(
            ui,
            "Multi-variant outputs",
            "Configure active assembly variants in the board inspector's Variants section",
            "Per-variant BOM & Pick & Place",
        );
    });
    sc::footer_note(ui, "Changes apply at once.", None);
    waiver_changed
}

/// Settings › Units & lists: length display units and list density/motion.
fn show_units_and_lists(
    ui: &mut egui::Ui,
    lists: &mut sparksmith_io::settings::ListSettings,
) -> bool {
    sc::group_heading(ui, "Units");
    sc::card(ui, "settings-units-card", |ui| {
        sc::value_row(ui, "Lengths", UNITS_NOTE, "Millimetres");
    });
    sc::group_heading(ui, "Lists");
    let changed = sc::card(ui, "settings-lists-card", |ui| lists_rows(ui, lists));
    sc::footer_note(ui, "Changes apply at once.", None);
    changed
}

/// Settings › About: version, website, and licence notices.
fn show_about(ui: &mut egui::Ui) {
    let version = crate::build_info::version();
    sc::group_heading(ui, "Sparksmith");
    sc::card(ui, "settings-about-card", |ui| {
        sc::value_row(ui, "Version", "Installed application version", &version);
        sc::divider(ui);
        sc::value_row(
            ui,
            "Website",
            "Documentation, releases, and source",
            sparksmith_core::product::WEBSITE,
        );
        sc::divider(ui);
        ui.add_space(8.0);
        kit::note(
            ui,
            "AGPL-3.0-only Open Source (commercial license also available). Designs \
             you create are 100% yours under any licence you choose. Built on \
             Solidcraft's engine. The licences and notices of everything in it come \
             with the package.",
        );
        ui.add_space(8.0);
    });
}

/// Settings › Updates: available-update banner, channel/version, automatic
/// check, relative last-checked timestamp, and Check now.
fn updates_rows(ui: &mut egui::Ui, page: &mut UpdatesPage) {
    let t = Tokens::get();
    let current_version = if page.current_version.is_empty() {
        sparksmith_update::current_version()
    } else {
        page.current_version.as_str()
    };
    let prerelease = if page.current_version.is_empty() {
        crate::updater::is_prerelease_version(current_version)
    } else {
        page.prerelease_channel
    };
    let last_checked = if page.last_checked.is_empty() {
        "Never"
    } else {
        page.last_checked.as_str()
    };

    if let Some(version) = page.available_version.clone() {
        ui.add_space(t.space_8);
        egui::Frame::NONE
            .fill(t.selected_bg)
            .stroke(egui::Stroke::new(1.2, t.form_primary))
            .corner_radius(t.radius_lg)
            .inner_margin(egui::Margin::symmetric(14, 12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = t.space_4;
                        let chip_row_h = (t.font_small + t.space_8).max(20.0);
                        ui.allocate_ui_with_layout(
                            egui::vec2(ui.available_width(), chip_row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = t.space_6;
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{} {version} is available",
                                        sparksmith_core::product::NAME
                                    ))
                                    .font(type_face::semibold(t.font_label))
                                    .color(t.selected_ink),
                                );
                                if page.available_prerelease {
                                    chip(ui, "Pre-release", ChipTone::Warning);
                                } else {
                                    chip(ui, "Stable", ChipTone::Success);
                                }
                            },
                        );
                        let action_tail = if page.updates_in_place {
                            "Review release notes and install in place"
                        } else {
                            "Release notes and package available to download"
                        };
                        let subtitle = match page.available_date.as_deref() {
                            Some(date) => format!("Released {date} · {action_tail}"),
                            None => action_tail.to_string(),
                        };
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(t.font_small)
                                .color(t.form_ink),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let cta = if page.updates_in_place {
                            "Review & update…"
                        } else {
                            "Review & download…"
                        };
                        if ui_kit::button(ui, cta, Button::Primary).clicked() {
                            page.open_updater = true;
                        }
                    });
                });
            });
        ui.add_space(t.space_4);
    }

    sc::group_heading(ui, "Software updates");
    sc::card(ui, "settings-updates-card", |ui| {
        let channel_desc = if prerelease {
            "Pre-release channel — receives beta and stable releases"
        } else {
            "Stable channel — receives stable releases only"
        };
        sc::setting_row(ui, "Installed version", channel_desc, None, 220.0, |ui| {
            let chip_row_h = (t.font_small + t.space_8).max(20.0);
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), chip_row_h),
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = t.space_6;
                    if prerelease {
                        chip(ui, "Pre-release", ChipTone::Warning);
                    } else {
                        chip(ui, "Stable", ChipTone::Success);
                    }
                    ui.label(
                        egui::RichText::new(current_version)
                            .font(type_face::semibold(t.font_label))
                            .color(t.form_ink),
                    );
                },
            );
        });
        sc::divider(ui);
        if page.can_check {
            page.changed |= sc::toggle_row(
                ui,
                "Check for updates automatically",
                "Checks GitHub releases at launch and once a day; sends no version or identifier",
                None,
                &mut page.automatic,
            );
            sc::divider(ui);
        }
        let status_desc = if !page.can_check && !page.status.is_empty() {
            page.status.as_str()
        } else if page.available_version.is_some() {
            "A newer release is ready to review"
        } else {
            "Checks GitHub releases for newer builds"
        };
        sc::setting_row(ui, "Last checked", status_desc, None, 220.0, |ui| {
            ui.spacing_mut().item_spacing.x = t.space_8;
            if ui_kit::button(ui, "Check now", Button::Enabled(true)).clicked() {
                page.check_now = true;
            }
            ui.label(
                egui::RichText::new(last_checked)
                    .font(type_face::medium(t.font_label))
                    .color(t.form_dim),
            );
        });
    });
    sc::footer_note(
        ui,
        "A check is one request to GitHub, naming nothing about you or your designs.",
        Some(("Learn about updates", "guide/updates")),
    );
}

fn reveal_rows(ui: &mut egui::Ui, reveal: &mut RevealSettings) -> bool {
    let command = if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    };
    let alt = if cfg!(target_os = "macos") {
        "Option"
    } else {
        "Alt"
    };
    let mut changed = sc::toggle_row(
        ui,
        "Hold to show keys",
        &format!("Hold {command} to show the keys of what is on screen"),
        Some("setting/keyboard.reveal.hold_badges"),
        &mut reveal.hold_badges,
    );
    sc::divider(ui);
    let mut ms = f64::from(reveal.hold_ms);
    let range = f64::from(*HOLD_MS_RANGE.start())..=f64::from(*HOLD_MS_RANGE.end());
    if sc::number_row(
        ui,
        "Hold for",
        "Delay before shortcut badges appear",
        Some("setting/keyboard.reveal.hold_ms"),
        &mut ms,
        "ms",
        range,
    ) {
        let ms = ms.round().clamp(
            f64::from(*HOLD_MS_RANGE.start()),
            f64::from(*HOLD_MS_RANGE.end()),
        );
        // In range by the clamp; the cast keeps the whole milliseconds.
        let ms = ms as u32;
        changed |= ms != reveal.hold_ms;
        reveal.hold_ms = ms;
    }
    sc::divider(ui);
    changed |= sc::toggle_row(
        ui,
        "Key tips",
        &format!("Tap {alt} for key tips on the ribbon"),
        Some("setting/keyboard.reveal.key_tips"),
        &mut reveal.key_tips,
    );
    changed
}

impl super::App {
    /// A key being recorded in Settings: taken before anything else reads
    /// keys, then set or held for Swap.
    pub(super) fn record_key(&mut self, ctx: &egui::Context) {
        if let Some((id, chord)) = self.settings_window.capture(ctx)
            && let Some(action) = self.settings_window.recorded(&self.registry, id, chord)
        {
            self.key_action(ctx, action);
        }
    }

    pub(super) fn open_system_windows(&self) -> [bool; 14] {
        [
            self.messages_open,
            self.help.open,
            self.settings_window.is_open(),
            self.live.is_open(),
            self.sources.card_open(),
            self.project_sync.is_open(),
            self.part_publish.is_open(),
            self.updater.is_open(),
            self.hardware_diff.is_open(),
            self.assembly.is_open(),
            self.reproducer.is_open(),
            self.firmware_export.is_open(),
            self.hub_part_publish.is_open(),
            self.team_files.is_open(),
        ]
    }

    /// One system window at a time, the newest; Esc closes it unless a
    /// key is being recorded in Settings.
    pub(super) fn system_windows(&mut self, ctx: &egui::Context) {
        if self.feedback_modal.open
            && !self.palette.is_open()
            && !self.settings_window.is_recording()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.feedback_modal.open = false;
            return;
        }
        let now = self.open_system_windows();
        let escape = now.contains(&true)
            && !self.palette.is_open()
            && !self.settings_window.is_recording()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            // A key conflict asked in Settings is answered first: no.
            && !self.settings_window.drop_question();
        let [
            messages,
            shortcuts,
            settings,
            live,
            sources,
            project_sync,
            part_publish,
            updates,
            hardware_diff,
            assembly,
            reproducer,
            firmware_export,
            hub_part_publish,
            team_files,
        ] = super::system_windows::one_window(self.system_windows, now, escape);
        self.messages_open = messages;
        if !shortcuts {
            self.help.close();
        }
        if !settings {
            self.settings_window.close();
        }
        if !live {
            self.live.close();
        }

        if !sources {
            self.sources.close_card();
        }
        if !project_sync {
            self.project_sync.close();
        }
        if !part_publish {
            self.part_publish.close();
        }
        if !updates {
            self.updater.close();
        }
        if !hardware_diff {
            self.hardware_diff.close();
        }
        if !assembly {
            self.assembly.close();
        }
        if !reproducer {
            self.reproducer.close();
        }
        if !firmware_export {
            self.firmware_export.close();
        }
        if !hub_part_publish {
            self.hub_part_publish.close();
        }
        if !team_files {
            self.team_files.close();
        }
        self.system_windows = [
            messages,
            shortcuts,
            settings,
            live,
            sources,
            project_sync,
            part_publish,
            updates,
            hardware_diff,
            assembly,
            reproducer,
            firmware_export,
            hub_part_publish,
            team_files,
        ];
    }

    /// Settings › Libraries from the user settings and the running registry.
    fn libraries_page(&mut self) {
        use crate::online_library::OnlineStatus;
        let e2ee_rotating = self.settings_window.e2ee_rotation_job.is_some();
        let page = &mut self.settings_window.libraries;
        page.e2ee_rotating = e2ee_rotating;
        page.changed = false;
        page.auto_save_changed = false;
        page.auto_save_designed_parts = self.sources.library_settings().auto_save_designed_parts;
        if !page.editing && page.error.is_none() {
            let setting = self.sources.registry_setting();
            page.url = setting.url;
            page.enabled = setting.enabled;
        }
        page.account = self.sources.online().map(|o| o.account());
        page.my_parts = self
            .sources
            .online()
            .filter(|o| matches!(o.account(), crate::online_library::AccountView::SignedIn(_)))
            .map(|o| (o.name(), o.my_parts().clone()));
        if page.my_parts.is_none() {
            page.confirm = None;
        }
        if self.settings_window.open
            && self.settings_window.page == SettingsPage::AccountLibraries
            && !page.e2ee_rotating
        {
            if let Ok(keyring) = sparksmith_assist::e2ee::load_keyring(&page.url) {
                page.e2ee_fingerprint = keyring
                    .active()
                    .map(sparksmith_assist::e2ee::AccountKeypair::fingerprint);
                page.e2ee_archived_count = keyring.archived().len();
            } else {
                page.e2ee_fingerprint = None;
                page.e2ee_archived_count = 0;
            }
        }
        page.e2ee_init_requested = false;
        page.e2ee_import_requested = false;
        page.e2ee_show_recovery_requested = false;
        page.e2ee_rotate_confirmed = false;
        page.may_sign_in = self.sources.online().is_some_and(|o| o.may_sign_in());
        page.account_note = self
            .sources
            .online()
            .and_then(|o| o.account_note().cloned());
        page.index = None;
        page.status = match (self.sources.online(), self.sources.online_problem()) {
            (_, Some(problem)) => Some((problem.to_owned(), true)),
            (Some(online), None) => {
                let name = online.name();
                match online.status() {
                    OnlineStatus::Syncing => {
                        let reading = format!("Reading the index of {name}…");
                        page.index = Some((reading, AccountAction::StopIndex));
                        None
                    }
                    OnlineStatus::Ready {
                        entries,
                        offline: None,
                    } => Some((format!("{name}: {entries} parts"), false)),
                    OnlineStatus::Ready {
                        offline: Some(date),
                        ..
                    } => {
                        let offline = format!("{name} is offline: searching its {date}");
                        page.index = Some((offline, AccountAction::ReadIndex));
                        None
                    }
                    OnlineStatus::Failed(error) => {
                        let again = "The index was not read".to_owned();
                        page.index = Some((again, AccountAction::ReadIndex));
                        Some((format!("{name}: {error}"), true))
                    }
                }
            }
            (None, None) => None,
        };
    }

    /// Poll an in-flight background two-phase E2EE key rotation worker (`SYNC-01`).
    fn poll_e2ee_rotation(&mut self) {
        let Some(rx) = &self.settings_window.e2ee_rotation_job else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok(outcome)) => {
                self.settings_window.e2ee_rotation_job = None;
                self.settings_window.libraries.e2ee_rotating = false;
                self.settings_window.libraries.e2ee_fingerprint =
                    Some(outcome.active_fingerprint.clone());
                self.settings_window.libraries.e2ee_archived_count = outcome.report.archived_count;
                self.settings_window.libraries.e2ee_note =
                    Some((outcome.report.summary_message(), false));
                self.project_sync
                    .show_recovery_modal(outcome.recovery_modal());
            }
            Ok(Err(err)) => {
                self.settings_window.e2ee_rotation_job = None;
                self.settings_window.libraries.e2ee_rotating = false;
                self.settings_window.libraries.e2ee_note = Some((err.to_string(), true));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.settings_window.e2ee_rotation_job = None;
                self.settings_window.libraries.e2ee_rotating = false;
                self.settings_window.libraries.e2ee_note = Some((
                    "E2EE key rotation worker stopped unexpectedly. Existing key left untouched."
                        .to_owned(),
                    true,
                ));
            }
        }
    }

    /// The Settings window while open.
    pub(super) fn settings(&mut self, ctx: &egui::Context) {
        self.poll_e2ee_rotation();
        let mut keyboard = self.sources.keyboard().clone();
        let mut require_reason = self.sources.require_waiver_reason();
        let mut default_profile = self.sources.default_rule_profile();
        self.settings_window.lists = self.sources.list_settings().clone();
        self.settings_window.lists_changed = false;
        self.settings_window.impedance_tolerance = self
            .sources
            .impedance_tolerance()
            .map_err(|e| e.to_string());
        self.settings_window.impedance_changed = false;
        let prior = self.sources.routing_prior().clone();
        let default_folder = sparksmith_route_infer::default_model_dir();
        let in_use = prior.folder.clone().or_else(|| default_folder.clone());
        let pending_pick = self.settings_window.routing_prior.pending_pick.take();
        self.settings_window.routing_prior = super::settings_window::RoutingPriorPage {
            enabled: prior.enabled,
            folder: prior
                .folder
                .as_ref()
                .map(|f| f.display().to_string())
                .unwrap_or_default(),
            strength: prior.strength.clamp(0.0, 1.0),
            default_folder: default_folder
                .map(|f| f.display().to_string())
                .unwrap_or_else(|| "none (no home folder)".into()),
            installed: in_use.is_some_and(|d| d.join("model.json").is_file()),
            changed: false,
            pending_pick,
        };
        let updates = self.sources.update_settings();
        let current_version = sparksmith_update::current_version();
        let offered = self.updater.offered(updates);
        self.settings_window.updates = super::settings_window::UpdatesPage {
            automatic: updates.automatic,
            can_check: self.updater.available(),
            status: self.updater.status_line(updates),
            current_version: current_version.to_string(),
            prerelease_channel: crate::updater::is_prerelease_version(current_version),
            last_checked: crate::updater::relative_last_checked(updates.last_check),
            available_version: offered.map(sparksmith_update::release::Release::version_text),
            available_date: offered.and_then(|r| r.published_at.clone()),
            available_prerelease: offered.is_some_and(|r| r.prerelease),
            updates_in_place: self.updater.updates_in_place(),
            changed: false,
            check_now: false,
            open_updater: false,
        };
        self.settings_window.studio_backdrop = self.scene.viewport.backdrop();
        self.settings_window.studio_preset = self.scene.viewport.studio_preset();
        self.settings_window.studio_changed = false;
        self.settings_window.auto_reload_linked_design =
            self.sources.interface_settings().auto_reload_linked_design;
        self.settings_window.theme_preference = self.theme_preference;
        self.settings_window.auto_reload_changed = false;
        self.settings_window.theme_changed = false;
        self.libraries_page();
        let reg_url = self.sources.registry_setting().url;
        let account_view = self.settings_window.libraries.account.clone();
        let may_sign_in = self.settings_window.libraries.may_sign_in;
        self.settings_window
            .ai
            .set_account(reg_url, account_view, may_sign_in);
        self.settings_window
            .ai
            .set_default_mode(self.assistant.conversation.mode);
        self.ask_account_ai_preferences(ctx);
        let (action, reveal_changed, waiver_changed, profile_changed) = self.settings_window.show(
            ctx,
            &self.registry,
            &mut keyboard.reveal,
            &mut require_reason,
            &mut default_profile,
            &self.keymap_problems,
        );
        if self.settings_window.studio_changed {
            self.scene
                .viewport
                .set_backdrop(self.settings_window.studio_backdrop);
            self.scene
                .viewport
                .set_studio_preset(self.settings_window.studio_preset);
            self.sources
                .set_viewport_3d_settings(self.scene.viewport.viewport_3d_settings());
        }
        if self.settings_window.theme_changed {
            self.theme_preference = self.settings_window.theme_preference;
            super::follow_system_theme(ctx, self.theme_preference, true);
        }
        if self.settings_window.auto_reload_changed || self.settings_window.theme_changed {
            self.sources.set_interface_settings(InterfaceSettings {
                auto_reload_linked_design: self.settings_window.auto_reload_linked_design,
                theme: self.theme_preference,
            });
        }
        if let Some(mode) = self.settings_window.ai.take_default_mode_change() {
            self.assistant.conversation.mode = mode;
        }
        if profile_changed {
            self.sources.set_default_rule_profile(default_profile);
        }
        if self.settings_window.updates.changed {
            let mut updates = self.sources.update_settings().clone();
            updates.automatic = self.settings_window.updates.automatic;
            self.sources.set_update_settings(updates);
        }
        if self.settings_window.updates.check_now {
            self.check_updates();
        }
        if self.settings_window.updates.open_updater {
            self.updater.open = true;
        }
        let ai_account_action = self.settings_window.ai.take_account_action();
        if let Some(chosen) = self.settings_window.ai.take_ai_mode_change() {
            let hub_mode = match chosen {
                sparksmith_assist::model::AiPrivacyMode::EuSovereign => {
                    sparksmith_assist::hub_review::AiPrivacyMode::EuSovereign
                }
                sparksmith_assist::model::AiPrivacyMode::EuHybrid => {
                    sparksmith_assist::hub_review::AiPrivacyMode::EuHybrid
                }
                sparksmith_assist::model::AiPrivacyMode::Frontier => {
                    sparksmith_assist::hub_review::AiPrivacyMode::Frontier
                }
            };
            self.dispatch_program_action(
                ctx,
                crate::program_hub_ui::ProgramHubAction::SetAccountAiMode(hub_mode),
            );
        }
        let libraries = &mut self.settings_window.libraries;
        let pending_action = libraries.account_action.take().or(ai_account_action);
        match pending_action {
            Some(AccountAction::Copy(code)) => ctx.copy_text(code),
            Some(AccountAction::Confirm(asked)) => libraries.confirm = Some(asked),
            Some(AccountAction::CancelPart) => libraries.confirm = None,
            Some(AccountAction::Part(part)) => {
                libraries.confirm = None;
                self.sources
                    .account_action(&AccountAction::Part(part.clone()));
                self.run_part_call(part.call());
            }
            Some(AccountAction::OpenBrowser(url)) => {
                if !crate::online_library::open_in_browser(&url) {
                    libraries.account_note =
                        Some((format!("Open {url} in your browser to sign in."), false));
                }
            }
            Some(AccountAction::SignIn) if self.sources.online().is_none() => {
                self.open_sign_in_flow();
            }
            Some(action) => self.sources.account_action(&action),
            None => {}
        }
        if std::mem::take(&mut self.settings_window.network_changed) {
            let config = self.settings_window.ai.config_dir();
            self.sources.set_network(config.as_deref());
        }
        let libraries = &mut self.settings_window.libraries;
        let want_e2ee_init = std::mem::take(&mut libraries.e2ee_init_requested);
        let want_e2ee_import = std::mem::take(&mut libraries.e2ee_import_requested);
        let want_e2ee_show_recovery = std::mem::take(&mut libraries.e2ee_show_recovery_requested);
        let want_e2ee_rotate = std::mem::take(&mut libraries.e2ee_rotate_confirmed);
        if libraries.auto_save_changed {
            let mut lib = self.sources.library_settings();
            lib.auto_save_designed_parts = libraries.auto_save_designed_parts;
            self.sources.set_library_settings(lib);
        }
        if libraries.changed {
            libraries.error = self
                .sources
                .set_registry(&libraries.url, libraries.enabled)
                .err();
        }
        if want_e2ee_init {
            let url = self.sources.registry_setting().url;
            match self.initialize_local_e2ee_key(&url) {
                Ok(fp) => {
                    self.settings_window.libraries.e2ee_fingerprint = Some(fp.clone());
                    self.settings_window.libraries.e2ee_note = Some((
                        format!(
                            "Generated X25519 keypair ({fp}) in OS keychain. Save your Recovery Key from the dialog."
                        ),
                        false,
                    ));
                }
                Err(err) => {
                    self.settings_window.libraries.e2ee_note = Some((err, true));
                }
            }
        }
        if want_e2ee_show_recovery {
            let url = self.sources.registry_setting().url;
            match super::e2ee_rotation::load_active_recovery_key_for_display(&url) {
                Ok(modal) => {
                    self.settings_window.libraries.e2ee_note = None;
                    self.project_sync.show_recovery_modal(modal);
                }
                Err(err) => {
                    self.settings_window.libraries.e2ee_note = Some((err, true));
                }
            }
        }
        if want_e2ee_rotate && self.settings_window.e2ee_rotation_job.is_none() {
            let url = self.sources.registry_setting().url;
            let (tx, rx) = std::sync::mpsc::channel();
            let wake = ctx.clone();
            self.settings_window.e2ee_rotation_job = Some(rx);
            self.settings_window.libraries.e2ee_rotating = true;
            self.settings_window.libraries.e2ee_note = Some((
                "Rotating E2EE key and re-wrapping encrypted projects on Hub…".to_owned(),
                false,
            ));
            std::thread::spawn(move || {
                let res = super::e2ee_rotation::run_safe_e2ee_key_rotation(&url);
                let _ = tx.send(res);
                wake.request_repaint();
            });
        }
        if want_e2ee_import {
            let url = self.sources.registry_setting().url;
            let raw = std::mem::take(&mut self.settings_window.libraries.e2ee_import_input);
            match sparksmith_assist::e2ee::AccountKeypair::from_recovery_key(&raw) {
                Ok(kp) => match sparksmith_assist::e2ee::activate_and_archive_previous(&url, &kp) {
                    Ok(activation) => {
                        let fp = activation.active_fingerprint.clone();
                        let wire = kp.to_wire_public_keys(None);
                        std::thread::spawn(move || {
                            if let Some(c) =
                                sparksmith_assist::e2ee::HubE2eeClient::from_keychain_optional(&url)
                            {
                                let _ = c.put_account_keys(&wire);
                            }
                        });
                        self.settings_window.libraries.e2ee_fingerprint = Some(fp.clone());
                        self.settings_window.libraries.e2ee_archived_count =
                            activation.archived_count;
                        self.settings_window.libraries.e2ee_note = Some((
                            format!("Imported Recovery Key into OS keychain ({fp})."),
                            false,
                        ));
                    }
                    Err(e) => {
                        self.settings_window.libraries.e2ee_note = Some((e.to_string(), true));
                    }
                },
                Err(e) => {
                    self.settings_window.libraries.e2ee_note = Some((e.to_string(), true));
                }
            }
        }
        if self.settings_window.lists_changed {
            let lists = std::mem::take(&mut self.settings_window.lists);
            self.sources.set_list_settings(lists);
            self.list_prefs(ctx);
        }
        if self.settings_window.impedance_changed
            && let Ok(pct) = self.settings_window.impedance_tolerance
        {
            // The checks of every path (Issues, production, the assistant)
            // run against the new value at once.
            self.sources.set_impedance_tolerance(pct);
            if let Err(reason) = self.sources.configure(&mut self.engine) {
                self.say(crate::kit::severity::Level::Warning, reason.to_string());
            }
        }
        if reveal_changed && let Err(reason) = self.sources.set_keyboard(keyboard) {
            self.say(crate::kit::severity::Level::Warning, reason);
        }
        if self.settings_window.routing_prior.changed {
            let page = &self.settings_window.routing_prior;
            let folder = page.folder.trim();
            let setting = sparksmith_io::settings::RoutingPriorSetting {
                enabled: page.enabled,
                folder: (!folder.is_empty()).then(|| std::path::PathBuf::from(folder)),
                strength: page.strength.clamp(0.0, 1.0),
            };
            self.autoroute
                .set_prior(crate::autoroute_worker::PriorConfig {
                    enabled: setting.enabled,
                    folder: setting.folder.clone(),
                    strength: setting.strength,
                });
            self.sources.set_routing_prior(setting);
        }
        if waiver_changed {
            // The engine refuses a waiver without a reason in every path of
            // this app (panels, assistant), not only at the Waive button.
            self.sources.set_require_waiver_reason(require_reason);
            if let Err(reason) = self.sources.configure(&mut self.engine) {
                self.say(crate::kit::severity::Level::Warning, reason.to_string());
            }
        }
        if let Some(action) = action {
            self.key_action(ctx, action);
        }
    }

    /// Apply a keymap change, then publish and keep the new keymap.
    pub(super) fn key_action(&mut self, ctx: &egui::Context, action: KeyAction) {
        let registry = std::sync::Arc::make_mut(&mut self.registry);
        if self.settings_window.apply(registry, action) {
            self.keymap_changed(ctx);
        }
    }

    /// Every reader sees the new keymap; the settings keep it.
    fn keymap_changed(&mut self, ctx: &egui::Context) {
        crate::keys::publish(ctx, &self.registry);
        let mut keyboard = self.sources.keyboard().clone();
        keyboard.bindings = crate::keymap::bindings(&self.registry, &self.keymap_problems);
        if let Err(reason) = self.sources.set_keyboard(keyboard) {
            self.say(crate::kit::severity::Level::Warning, reason);
        }
    }
}

/// The Lists section: row density and motion. Returns whether either
/// changed.
fn lists_rows(ui: &mut egui::Ui, lists: &mut sparksmith_io::settings::ListSettings) -> bool {
    use sparksmith_io::settings::ListDensity;
    let mut changed = sc::choice_row(
        ui,
        "Rows",
        "Row height and density in lists, tables, and the Browser",
        Some("setting/lists.density"),
        &mut lists.density,
        &[
            (ListDensity::Compact, "Compact".to_owned()),
            (ListDensity::Comfortable, "Comfortable".to_owned()),
        ],
    );
    sc::divider(ui);
    changed |= sc::choice_row(
        ui,
        "Motion",
        "Reduce list and transition animations",
        Some("setting/lists.reduced_motion"),
        &mut lists.reduced_motion,
        &[
            (None, "As the system".to_owned()),
            (Some(false), "Full".to_owned()),
            (Some(true), "Reduced".to_owned()),
        ],
    );
    changed
}

/// The Browser section: whether components are grouped by category.
/// Returns whether it changed.
fn browser_rows(ui: &mut egui::Ui, lists: &mut sparksmith_io::settings::ListSettings) -> bool {
    let mut grouped = !lists.flat_components;
    let changed = sc::toggle_row(
        ui,
        "Group components by category",
        "Organise components under Passives, ICs, Connectors, and other categories",
        Some("setting/lists.flat_components"),
        &mut grouped,
    );
    lists.flat_components = !grouped;
    changed
}

/// The Default fab profile choices: the shipped default, then every
/// readable profile of the user's library by name, then the shipped ones
/// none of them replaces.
fn profile_choices() -> Vec<(Option<String>, String)> {
    use sparksmith_io::rule_profiles::{ProfileLibrary, shipped_from_env};
    let shipped = sparksmith_io::new_project::shipped().map(|d| d.fab_profile);
    let listing = sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .and_then(|dirs| ProfileLibrary::from_dirs(&dirs).ok()?.list().ok());
    let profiles: Vec<_> = match listing {
        Some(listing) => listing
            .profiles
            .into_iter()
            .chain(listing.builtins)
            .collect(),
        None => shipped_from_env().unwrap_or_default(),
    };
    let default = profiles
        .iter()
        .find(|p| shipped.as_ref().is_ok_and(|id| *id == p.id))
        .map_or_else(
            || "Shipped default".to_owned(),
            |p| format!("Shipped default ({})", p.name),
        );
    std::iter::once((None, default))
        .chain(profiles.into_iter().map(|p| (Some(p.id), p.name)))
        .collect()
}

/// Account & libraries page (`SERVICES › Account & libraries`): Hub sign-in,
/// online parts registry, published parts, and OS-keychain E2EE keys.
fn libraries_rows(ui: &mut egui::Ui, page: &mut LibrariesPage) {
    sc::group_heading(ui, "Sparksmith account");
    sc::card(ui, "settings-account-card", |ui| {
        if let Some(view) = &page.account {
            ui.add_space(6.0);
            page.account_action =
                account_rows(ui, view, page.may_sign_in).or(page.account_action.take());
            ui.add_space(6.0);
        } else {
            sc::setting_row(
                ui,
                "Sparksmith Hub",
                "Sign in to sync projects, use Sparksmith AI credits, and publish parts to the Hub",
                None,
                210.0,
                |ui| {
                    if kit::primary(ui, "Sign in to Sparksmith Hub", true).clicked() {
                        page.account_action = Some(AccountAction::SignIn);
                    }
                },
            );
        }
        if let Some((note, problem)) = &page.account_note {
            kit::status(
                ui,
                note,
                if *problem {
                    kit::Tone::Error
                } else {
                    kit::Tone::Dim
                },
            );
            ui.add_space(6.0);
        }
    });

    sc::group_heading(ui, "Local library");
    sc::card(ui, "settings-local-library-card", |ui| {
        page.auto_save_changed |= sc::toggle_row(
            ui,
            "Auto-save designed parts to My Local Library",
            "Automatically save newly designed custom and device-specific parts locally so future boards reuse them",
            Some("setting/library.auto_save_designed_parts"),
            &mut page.auto_save_designed_parts,
        );
    });

    sc::group_heading(ui, "Online parts library");
    sc::card(ui, "settings-libraries-card", |ui| {
        page.changed |= sc::toggle_row(
            ui,
            "Search the online library",
            "Placing a part copies it into the project; nothing needs the network later",
            Some("setting/registries.enabled"),
            &mut page.enabled,
        );
        sc::divider(ui);
        let field = sc::text_row(
            ui,
            "Online library",
            "HTTPS registry URL or a local registry server on this computer",
            Some("setting/registries.url"),
            &mut page.url,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
            page.error.is_some(),
        );
        page.editing = field.has_focus();
        if field.lost_focus() {
            page.changed = true;
        }
        if let Some(error) = &page.error {
            kit::field_error(ui, &field, error, true);
        }
        if let Some((status, action)) = &page.index {
            sc::divider(ui);
            let (label, action) = match action {
                AccountAction::StopIndex => ("Stop", AccountAction::StopIndex),
                _ => ("Try again", AccountAction::ReadIndex),
            };
            ui.add_space(4.0);
            if kit::summary_row(ui, status, Some(label)) {
                page.account_action = Some(action);
            }
            ui.add_space(4.0);
        }
        if let Some((status, problem)) = &page.status {
            kit::status(
                ui,
                status,
                if *problem {
                    kit::Tone::Error
                } else {
                    kit::Tone::Dim
                },
            );
            ui.add_space(4.0);
        }
        if let Some((registry, parts)) = &page.my_parts {
            sc::divider(ui);
            ui.add_space(6.0);
            page.account_action = my_parts_rows(ui, registry, parts, page.confirm.as_ref())
                .or(page.account_action.take());
            ui.add_space(6.0);
        }
    });

    ui.add_space(8.0);
    kit::section(
        ui,
        "settings-e2ee-keys",
        "End-to-End Encryption Keys",
        false,
        None,
        |ui| {
            e2ee_keys_card(ui, page);
        },
    );
    sc::footer_note(
        ui,
        "Online rows come after your project and library folders and say whether a person reviewed them.",
        Some(("Learn about libraries", "guide/libraries")),
    );
}

fn e2ee_keys_card(ui: &mut egui::Ui, page: &mut LibrariesPage) {
    sc::card(ui, "settings-e2ee-card", |ui| {
        let key_desc = match (&page.e2ee_fingerprint, page.e2ee_archived_count) {
            (Some(fp), n) if n > 0 => {
                format!(
                    "{fp} · {} archived",
                    kit::counted(n, "previous key", "previous keys")
                )
            }
            (Some(fp), _) => fp.clone(),
            (None, _) => "Not initialized".to_owned(),
        };
        sc::setting_row(ui, "X25519 key", &key_desc, None, 180.0, |ui| {
            if page.e2ee_fingerprint.is_none() {
                if ui_kit::button(ui, "Initialize E2EE Key…", Button::Normal).clicked() {
                    page.e2ee_init_requested = true;
                }
            } else if page.e2ee_rotating {
                ui.label(egui::RichText::new("Rotating key…").small().weak());
            } else {
                ui.label(egui::RichText::new("Active in OS keychain").small().weak());
            }
        });
        if page.e2ee_fingerprint.is_some() {
            ui.add_space(4.0);
            kit::actions(ui, |ui| {
                let ready = !page.e2ee_rotating;
                if ui_kit::button(ui, "Show Recovery Key", Button::Enabled(ready)).clicked() {
                    page.e2ee_show_recovery_requested = true;
                }
                if ui_kit::button(ui, "Rotate E2EE Key…", Button::Enabled(ready)).clicked() {
                    page.e2ee_rotate_confirm_open = true;
                }
            });
            ui.add_space(4.0);
            kit::note(
                ui,
                "Your E2EE key is active in the OS keychain. Rotating generates a new keypair, re-wraps all writable encrypted projects on Hub, archives previous keys locally so read-only projects remain readable, and displays a new Recovery Key.",
            );
            ui.add_space(4.0);
        }
        sc::divider(ui);
        sc::text_row(
            ui,
            "Recovery Key",
            "Paste a 24-word or SSK1-... recovery key to import into the OS keychain",
            None,
            &mut page.e2ee_import_input,
            "SSK1-…",
            false,
        );
        ui.add_space(4.0);
        kit::actions(ui, |ui| {
            let can_import = !page.e2ee_import_input.trim().is_empty() && !page.e2ee_rotating;
            if ui_kit::button(ui, "Import Recovery Key", Button::Enabled(can_import)).clicked() {
                page.e2ee_import_requested = true;
            }
        });
        if let Some((msg, is_err)) = &page.e2ee_note {
            kit::status(
                ui,
                msg,
                if *is_err {
                    kit::Tone::Error
                } else {
                    kit::Tone::Dim
                },
            );
        }
        ui.add_space(6.0);
    });
}

/// Confirmation modal shown before starting a two-phase E2EE key rotation (`SYNC-01`).
fn e2ee_rotate_confirm_modal(ctx: &egui::Context, page: &mut LibrariesPage) {
    let modal_id = egui::Id::unique("settings-e2ee-rotate-confirm");
    let mut keep_open = true;
    let closed = ui_kit::Window::new(modal_id, "warning", "Rotate E2EE Key?").show_body(ctx, |ui| {
        ctx.move_to_top(ui.layer_id());
        kit::refusal_wrapped(
            ui,
            "Rotating your E2EE key generates a new X25519 keypair and re-wraps all writable encrypted projects on Sparksmith Hub before activating the new key.",
        );
        if let Some(fp) = &page.e2ee_fingerprint {
            kit::value_row(ui, "Current key", fp);
        }
        kit::note(
            ui,
            "• All writable encrypted projects on Hub will be re-wrapped to your new keypair.",
        );
        kit::note(
            ui,
            "• Previous keys are archived locally in your OS keychain so read-only / viewer projects remain readable.",
        );
        kit::note(
            ui,
            "• If Hub is unreachable or rejects the update, your current active keypair stays untouched.",
        );
        kit::note(
            ui,
            "• A new 24-word / hex Recovery Key will be shown immediately after rotation — save it offline.",
        );
        ui.add_space(4.0);
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                keep_open = false;
            }
            if ui_kit::button(ui, "Rotate & Re-wrap Projects", Button::Primary).clicked() {
                page.e2ee_rotate_confirmed = true;
                keep_open = false;
            }
        });
    });
    if closed || !keep_open {
        page.e2ee_rotate_confirm_open = false;
    }
}

/// "My parts": the parts the person published, each with its visibility
/// and where it stands (gate, trust, moderation) and the gate's findings;
/// Make public for a private part and Withdraw for a public one, each
/// confirmed in words first. What was pressed.
fn my_parts_rows(
    ui: &mut egui::Ui,
    registry: &str,
    view: &crate::online_library::MyPartsView,
    confirm: Option<&crate::online_library::PartAction>,
) -> Option<AccountAction> {
    use crate::online_library::{MyPartsView as V, PartAction};
    use sparksmith_automation::session::online::{Gate, Moderation, Trust, Visibility};
    let mut action = None;
    let read = matches!(view, V::Read(_) | V::Failed(_));
    let header = if read { "Refresh" } else { "Show" };
    let busy = matches!(view, V::Reading);
    if kit::summary_row(ui, "My parts", (!busy).then_some(header)) {
        action = Some(AccountAction::ReadMyParts);
    }
    let parts = match view {
        V::Unread => return action,
        V::Reading => {
            kit::status(ui, "Reading your parts…", kit::Tone::Dim);
            return action;
        }
        V::Failed(error) => {
            kit::status(ui, error, kit::Tone::Error);
            return action;
        }
        V::Read(parts) => parts,
    };
    if let Some(offline) = &parts.offline {
        kit::status(
            ui,
            &format!("{} Your parts as last read.", offline.reason),
            kit::Tone::Warning,
        );
    }
    if parts.parts.is_empty() {
        kit::status(ui, "You have not published any parts yet.", kit::Tone::Dim);
    }
    for part in &parts.parts {
        let visibility = match part.visibility {
            Visibility::Public => "public",
            Visibility::Private => "private",
            Visibility::Link => "unlisted",
        };
        let state = match (part.moderation, part.gate, part.trust) {
            (Some(Moderation::Hidden), ..) => "hidden by the moderators",
            (Some(Moderation::Withdrawn), ..) => "withdrawn",
            (Some(Moderation::Removed), ..) => "removed",
            (None, Gate::Queued, _) => "waiting for the gate",
            (None, Gate::Refused, _) => "refused by the gate",
            (None, Gate::Passed, Some(Trust::Reviewed)) => "reviewed",
            (None, Gate::Passed, Some(Trust::Community)) => "community",
            (None, Gate::Passed, None) => "passed the gate",
        };
        let offer = match (part.moderation, part.gate, part.visibility) {
            (None, Gate::Refused, _) | (Some(_), ..) => None,
            (None, _, Visibility::Public) => Some(PartAction::Withdraw(part.id.clone())),
            (None, _, Visibility::Private) => Some(PartAction::MakePublic(part.id.clone())),
            // Unlisted parts come with the Personal plan.
            (None, _, Visibility::Link) => None,
        };
        let label = offer.as_ref().map(|o| match o {
            PartAction::MakePublic(_) => "Make public",
            PartAction::Withdraw(_) => "Withdraw",
        });
        let summary = format!(
            "{} · {}@{} · {visibility} · {state}",
            part.title, part.id, part.version
        );
        if kit::summary_row(ui, &summary, label)
            && let Some(offer) = offer.clone()
        {
            action = Some(AccountAction::Confirm(offer));
        }
        for finding in &part.findings {
            kit::status(
                ui,
                &format!("{} ({})", finding.message, finding.code),
                kit::Tone::Error,
            );
        }
        if let Some(asked) = confirm.filter(|c| offer.as_ref() == Some(*c)) {
            kit::status(ui, &asked.question(registry), kit::Tone::Warning);
            kit::actions(ui, |ui| {
                let yes = match asked {
                    PartAction::MakePublic(_) => "Yes, make it public",
                    PartAction::Withdraw(_) => "Yes, withdraw it",
                };
                if ui_kit::button(ui, yes, Button::Enabled(true)).clicked() {
                    action = Some(AccountAction::Part(asked.clone()));
                }
                if ui_kit::button(ui, "Cancel", Button::Enabled(true)).clicked() {
                    action = Some(AccountAction::CancelPart);
                }
            });
        }
    }
    action
}

/// The online library's sign-in: signed out with Sign in, the code to
/// confirm in the browser with Open browser, Copy code and Cancel, or who
/// is signed in with Sign out. What was pressed.
fn account_rows(
    ui: &mut egui::Ui,
    view: &crate::online_library::AccountView,
    may_sign_in: bool,
) -> Option<AccountAction> {
    use crate::online_library::AccountView as V;
    let mut action = None;
    match view {
        V::Reading => {
            kit::status(ui, "Reading your sign-in…", kit::Tone::Dim);
        }
        V::SignedOut if may_sign_in => {
            if kit::summary_row(ui, "Not signed in", Some("Sign in…")) {
                action = Some(AccountAction::SignIn);
            }
            kit::note(
                ui,
                "Downloading parts and syncing projects need a free account.",
            );
        }
        V::SignedOut => {
            kit::status(
                ui,
                "Signing in needs an https:// online library or one on this computer.",
                kit::Tone::Dim,
            );
        }
        V::Requesting => {
            if kit::summary_row(ui, "Asking for a sign-in code…", Some("Cancel")) {
                action = Some(AccountAction::Cancel);
            }
        }
        V::Code(code) => {
            kit::value_row(ui, "Sign-in code", &code.user_code);
            kit::status(
                ui,
                &format!(
                    "Confirm this code at {} to sign in. Waiting for the browser…",
                    code.pages.manual()
                ),
                kit::Tone::Dim,
            );
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, code.pages.button_label(), Button::Enabled(true)).clicked() {
                    action = Some(AccountAction::OpenBrowser(code.pages.browser().to_string()));
                }
                if ui_kit::button(ui, "Copy code", Button::Enabled(true)).clicked() {
                    action = Some(AccountAction::Copy(code.user_code.clone()));
                }
                if ui_kit::button(ui, "Cancel", Button::Enabled(true)).clicked() {
                    action = Some(AccountAction::Cancel);
                }
            });
        }
        V::SignedIn(name) => {
            let who = match name {
                Some(name) => format!("Signed in as {name}"),
                None => "Signed in".to_owned(),
            };
            if kit::summary_row(ui, &who, Some("Sign out")) {
                action = Some(AccountAction::SignOut);
            }
        }
        V::SigningOut => {
            if kit::summary_row(
                ui,
                "Telling the online library you signed out…",
                Some("Stop"),
            ) {
                action = Some(AccountAction::StopSignOut);
            }
        }
    }
    action
}

/// What lengths show in. Beta.2 QA BUG-S1-15: there was no word of units
/// in Settings. Lengths show in millimetres only; inch and mil display is
/// deferred (every length label and field would read the choice), so the
/// section says so and how to type an inch value meanwhile.
pub(crate) const UNITS_NOTE: &str = "Inch and mil display is not available yet. Dimensions \
     and parameters take an inch value typed with its unit, such as 1 in or 100 mil.";

/// The learned routing prior rows: on/off with live status pill, strength
/// slider (0.0–1.0), and model folder with "Browse…" folder picker.
fn routing_prior_rows(ui: &mut egui::Ui, page: &mut RoutingPriorPage) {
    if let Some(rx) = &page.pending_pick {
        match rx.try_recv() {
            Ok(Some(dir)) => {
                page.pending_pick = None;
                page.folder = dir.display().to_string();
                page.installed = dir.join("model.json").is_file();
                page.changed = true;
            }
            Ok(None) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                page.pending_pick = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
    }
    page.changed |= sc::setting_row(
        ui,
        "Learned Routing Prior (GPU)",
        "Use a local GPU prior model to guide SparkRoute autorouting",
        Some("setting/routing_prior.enabled"),
        150.0,
        |ui| {
            let toggled = ui_kit::ToggleSwitch::new("Learned Routing Prior (GPU)")
                .show(ui, &mut page.enabled)
                .changed();
            let (pill_level, pill_text) = if !page.enabled {
                (None, "Off")
            } else if page.installed {
                (Some(kit::severity::Level::Ok), "Model ready")
            } else {
                (Some(kit::severity::Level::Warning), "No model")
            };
            kit::status_chip(ui, pill_level, pill_text);
            toggled
        },
    );
    sc::divider(ui);
    page.changed |= sc::setting_row(
        ui,
        "Prior strength",
        "Blending weight of the learned prior during autorouting (0.00–1.00)",
        None,
        224.0,
        |ui| {
            let t = Tokens::get();
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), t.control_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.spacing_mut().slider_width =
                        (ui.available_width() - 6.0 * t.space_8).max(t.space_24);
                    let resp = ui.add(
                        egui::Slider::new(&mut page.strength, 0.0..=1.0)
                            .show_value(true)
                            .custom_formatter(|v, _| format!("{v:.2}")),
                    );
                    kit::named_by_row(ui, resp).changed()
                },
            )
            .inner
        },
    );
    page.strength = page.strength.clamp(0.0, 1.0);
    sc::divider(ui);
    let mut browse = false;
    let folder = sc::setting_row(
        ui,
        "Model folder",
        &format!("Leave empty for default ({})", page.default_folder),
        None,
        280.0,
        |ui| {
            let t = Tokens::get();
            let picking = page.pending_pick.is_some();
            ui.allocate_ui_with_layout(
                egui::vec2(ui.available_width(), t.control_height),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    let browse_w = 76.0;
                    let field_w = (ui.available_width() - browse_w - t.space_4).max(60.0);
                    let resp = ui
                        .allocate_ui(egui::vec2(field_w, t.control_height), |ui| {
                            kit::text_field(
                                ui,
                                "routing-prior-folder",
                                &mut page.folder,
                                &page.default_folder,
                                false,
                            )
                        })
                        .inner;
                    if ui_kit::button(ui, "Browse…", ui_kit::Button::Enabled(!picking))
                        .on_hover_text("Choose a folder containing model.json")
                        .clicked()
                    {
                        browse = true;
                    }
                    resp
                },
            )
            .inner
        },
    );
    if folder.lost_focus() || (folder.changed() && !folder.has_focus()) {
        page.changed = true;
    }
    if browse {
        let start = if page.folder.trim().is_empty() {
            std::path::PathBuf::from(&page.default_folder)
        } else {
            std::path::PathBuf::from(page.folder.trim())
        };
        let mut dialog =
            crate::file_picker::dialog(ui.ctx()).set_title("Choose routing prior folder");
        if start.is_dir() {
            dialog = dialog.set_directory(&start);
        }
        if let Ok(rx) =
            crate::file_picker::pick_folder(ui.ctx(), dialog, "sparksmith-routing-prior-dir")
        {
            page.pending_pick = Some(rx);
        }
    }
    if page.enabled {
        let (text, tone) = if page.installed {
            ("Model installed", kit::Tone::Dim)
        } else {
            (
                "No model.json in the folder: routing stays classical",
                kit::Tone::Warning,
            )
        };
        kit::status(ui, text, tone);
        ui.add_space(6.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Key as K;

    /// "My parts" drawn once with `events`: what was pressed, and each
    /// button's and label's name with its place.
    fn my_parts_frame(
        ctx: &egui::Context,
        view: &crate::online_library::MyPartsView,
        confirm: Option<&crate::online_library::PartAction>,
        events: Vec<egui::Event>,
    ) -> (
        Option<AccountAction>,
        Vec<(egui::accesskit::Role, String, egui::Rect)>,
    ) {
        let mut action = None;
        let out = crate::test_frame::run(
            ctx,
            egui::RawInput {
                events,
                ..Default::default()
            },
            |ui| action = my_parts_rows(ui, "parts.test", view, confirm),
        );
        let nodes = out
            .platform_output
            .accesskit_update
            .map(|update| {
                update
                    .nodes
                    .into_iter()
                    .map(|(_, node)| {
                        let name = node
                            .label()
                            .or_else(|| node.value())
                            .unwrap_or_default()
                            .to_owned();
                        let rect = node.bounds().map_or(egui::Rect::NOTHING, |b| {
                            egui::Rect::from_min_max(
                                egui::pos2(b.x0 as f32, b.y0 as f32),
                                egui::pos2(b.x1 as f32, b.y1 as f32),
                            )
                        });
                        (node.role(), name, rect)
                    })
                    .collect()
            })
            .unwrap_or_default();
        (action, nodes)
    }

    /// Press the button named `name` of "My parts": what was pressed.
    fn press_in_my_parts(
        ctx: &egui::Context,
        view: &crate::online_library::MyPartsView,
        confirm: Option<&crate::online_library::PartAction>,
        name: &str,
    ) -> Result<Option<AccountAction>, String> {
        let (_, nodes) = my_parts_frame(ctx, view, confirm, Vec::new());
        let at = nodes
            .iter()
            .find(|(role, n, _)| *role == egui::accesskit::Role::Button && n == name)
            .map(|(_, _, rect)| rect.center())
            .ok_or_else(|| format!("no button {name}: {nodes:?}"))?;
        my_parts_frame(ctx, view, confirm, vec![egui::Event::PointerMoved(at)]);
        let mut pressed = None;
        for down in [true, false] {
            let (action, _) = my_parts_frame(
                ctx,
                view,
                confirm,
                vec![egui::Event::PointerButton {
                    pos: at,
                    button: egui::PointerButton::Primary,
                    pressed: down,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
            pressed = pressed.or(action);
        }
        Ok(pressed)
    }

    /// Each published part says its visibility and where it stands; a
    /// private one offers Make public and a public one Withdraw, each only
    /// after the person confirmed the plain-words question; the gate's
    /// findings show under a refused one, which offers nothing.
    #[test]
    fn my_parts_lists_each_part_and_confirms_a_change() -> Result<(), Box<dyn std::error::Error>> {
        use crate::online_library::{MyPartsView, PartAction};
        use sparksmith_automation::session::online::{
            Gate, GateWords, MyParts, OnlinePart, Trust, Visibility,
        };
        let row = |id: &str, visibility, gate, trust| OnlinePart {
            id: id.into(),
            version: "1.0.0".into(),
            title: "Resistor".into(),
            visibility,
            gate,
            findings: Vec::new(),
            trust,
            moderation: None,
        };
        let mut refused = row("maker/ex-bad", Visibility::Public, Gate::Refused, None);
        refused.findings.push(GateWords {
            code: "library.pad_unmapped".into(),
            message: "Pad 3 lands no pin.".into(),
        });
        let view = MyPartsView::Read(MyParts {
            total: 4,
            offline: None,
            parts: vec![
                row("maker/ex-private", Visibility::Private, Gate::Passed, None),
                // Unlisted parts come with the Personal plan: no action yet.
                row("maker/ex-link", Visibility::Link, Gate::Passed, None),
                row(
                    "maker/ex-public",
                    Visibility::Public,
                    Gate::Passed,
                    Some(Trust::Community),
                ),
                refused,
            ],
        });
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let (_, nodes) = my_parts_frame(&ctx, &view, None, Vec::new());
        let names: Vec<&str> = nodes.iter().map(|(_, n, _)| n.as_str()).collect();
        let shows = |text: &str| names.iter().any(|n| n.contains(text));
        assert!(
            shows("Resistor · maker/ex-private@1.0.0 · private · passed the gate"),
            "{names:?}"
        );
        assert!(
            shows("maker/ex-public@1.0.0 · public · community"),
            "{names:?}"
        );
        assert!(
            shows("maker/ex-bad@1.0.0 · public · refused by the gate"),
            "{names:?}"
        );
        assert!(
            shows("Pad 3 lands no pin. (library.pad_unmapped)"),
            "{names:?}"
        );
        let mut buttons: Vec<&str> = nodes
            .iter()
            .filter(|(role, ..)| *role == egui::accesskit::Role::Button)
            .map(|(_, n, _)| n.as_str())
            .collect();
        buttons.sort_unstable();
        assert_eq!(
            buttons,
            vec!["Make public", "Refresh", "Withdraw"],
            "{names:?}"
        );

        let make_public = PartAction::MakePublic("maker/ex-private".into());
        assert_eq!(
            press_in_my_parts(&ctx, &view, None, "Make public")?,
            Some(AccountAction::Confirm(make_public.clone()))
        );
        let (_, nodes) = my_parts_frame(&ctx, &view, Some(&make_public), Vec::new());
        assert!(
            nodes
                .iter()
                .any(|(_, n, _)| n.contains("cannot be made private again")),
            "{nodes:?}"
        );
        assert_eq!(
            press_in_my_parts(&ctx, &view, Some(&make_public), "Yes, make it public")?,
            Some(AccountAction::Part(make_public))
        );
        let withdraw = PartAction::Withdraw("maker/ex-public".into());
        assert_eq!(
            press_in_my_parts(&ctx, &view, None, "Withdraw")?,
            Some(AccountAction::Confirm(withdraw.clone()))
        );
        assert_eq!(
            press_in_my_parts(&ctx, &view, Some(&withdraw), "Cancel")?,
            Some(AccountAction::CancelPart)
        );
        Ok(())
    }

    /// With no default of the person's own, the choice names the shipped one
    /// a new board starts with: there is no choice of none.
    #[test]
    fn the_default_profile_choice_names_the_shipped_one() {
        let choices = profile_choices();
        let (none, rest) = (choices.first(), choices.get(1..).unwrap_or_default());
        assert!(
            none.is_some_and(|(id, name)| id.is_none() && name.starts_with("Shipped default (")),
            "{choices:?}"
        );
        assert!(rest.iter().all(|(id, _)| id.is_some()), "{choices:?}");
    }

    /// One frame with a key press: what the window captured and how many
    /// events are left for the canvases and the key dispatcher.
    fn press(
        ctx: &egui::Context,
        window: &mut SettingsWindow,
        key: K,
    ) -> (Option<(String, Chord)>, usize) {
        let mut out = (None, 0);
        crate::test_frame::run(
            ctx,
            egui::RawInput {
                events: vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                }],
                ..Default::default()
            },
            |ui| {
                out.0 = window.capture(ui.ctx());
                out.1 = ui.input(|i| i.events.len());
            },
        );
        out
    }

    /// Settings is taller than its window: the body scrolls, and wheel
    /// scrolling brings its last row fully into view instead of leaving
    /// it cut at the window's bottom edge.
    #[test]
    fn the_settings_body_scrolls_to_its_last_row() -> Result<(), String> {
        fn texts(shape: &egui::Shape, clip: egui::Rect, out: &mut Vec<(egui::Rect, egui::Rect)>) {
            match shape {
                egui::Shape::Text(t) => out.push((t.galley.rect.translate(t.pos.to_vec2()), clip)),
                egui::Shape::Vec(v) => v.iter().for_each(|s| texts(s, clip, out)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        window.open();
        window.set_page(SettingsPage::Keyboard);
        let (mut reveal, mut reason) = (RevealSettings::default(), false);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1380.0, 900.0));
        let mut frame = |events: Vec<egui::Event>| {
            let out = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    window.show(
                        ui.ctx(),
                        &registry,
                        &mut reveal,
                        &mut reason,
                        &mut None,
                        &[],
                    );
                },
            );
            let mut all = Vec::new();
            for shape in &out.shapes {
                texts(&shape.shape, shape.clip_rect, &mut all);
            }
            all
        };
        for _ in 0..3 {
            frame(vec![]);
        }
        let below = |all: &[(egui::Rect, egui::Rect)]| {
            all.iter()
                .filter(|(text, clip)| text.bottom() > clip.bottom() + 0.5)
                .count()
        };
        assert!(
            below(&frame(vec![])) > 0,
            "the body is taller than the window"
        );
        // Run 3, finding 19: the card takes the room the screen leaves
        // (it once kept its first frame's height and cut a row mid-screen).
        let card = ctx
            .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
            .ok_or("no Settings card")?;
        assert!(
            card.bottom() > screen.bottom() - 120.0,
            "the card stops at {card:?}"
        );
        let right_pane_point = egui::pos2(card.right() - 140.0, card.center().y);
        let wheel = egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -400.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        };
        for _ in 0..30 {
            frame(vec![
                egui::Event::PointerMoved(right_pane_point),
                wheel.clone(),
            ]);
        }
        let end = frame(vec![]);
        assert_eq!(below(&end), 0, "every row is reachable");
        Ok(())
    }

    /// Clicking a key cap records the next chord, which no one else sees;
    /// a free chord is set at once, Esc cancels, and a taken chord names
    /// its holder and waits for Swap.
    #[test]
    fn recording_sets_cancels_or_offers_a_swap() -> Result<(), String> {
        let ctx = egui::Context::default();
        let mut registry = Registry::standard();
        let mut window = SettingsWindow::default();
        window.record("route.width-next");
        let (captured, left) = press(&ctx, &mut window, K::Q);
        assert_eq!(left, 0, "the key reaches nothing else");
        let (id, chord) = captured.ok_or("captured")?;
        let action = window.recorded(&registry, id, chord).ok_or("free key")?;
        assert!(window.apply(&mut registry, action));
        let width = registry.get("route.width-next").ok_or("width")?;
        assert_eq!(registry.chord(width), Some(Chord::key(K::Q)));

        window.record("pcb.fill");
        let (captured, _) = press(&ctx, &mut window, K::Escape);
        assert_eq!(captured, None, "Esc cancels");
        assert!(!window.is_recording());

        window.record("pcb.tune");
        let (captured, _) = press(&ctx, &mut window, K::B);
        let (id, chord) = captured.ok_or("captured")?;
        assert_eq!(window.recorded(&registry, id, chord), None);
        assert_eq!(
            window.pending().map(|p| p.other.as_str()),
            Some("pcb.board-shape")
        );
        assert!(window.apply(&mut registry, KeyAction::Swap));
        let chord = |r: &Registry, id: &str| r.get(id).and_then(|c| r.chord(c));
        assert_eq!(chord(&registry, "pcb.tune"), Some(Chord::key(K::B)));
        assert_eq!(chord(&registry, "pcb.board-shape"), Some(Chord::key(K::T)));
        // Reset to a default another command now holds offers the swap back.
        let reset = KeyAction::Set("pcb.tune".into(), Some(Chord::key(K::T)));
        assert!(!window.apply(&mut registry, reset));
        assert_eq!(
            window.pending().map(|p| p.other.as_str()),
            Some("pcb.board-shape")
        );
        assert!(window.apply(&mut registry, KeyAction::Swap));
        assert!(window.apply(&mut registry, KeyAction::ResetAll));
        assert!(registry.overrides().is_empty());
        Ok(())
    }

    /// GUI-10: Settings › Account & libraries description text and
    /// Interface › Key reveal text must wrap cleanly without elision or
    /// right-edge scrollbar clipping at default Settings width.
    #[test]
    fn gui10_settings_libraries_hint_and_key_reveal_do_not_truncate() -> Result<(), String> {
        fn collect(
            shape: &egui::Shape,
            clip: egui::Rect,
            out: &mut Vec<(String, bool, egui::Rect, egui::Rect)>,
        ) {
            match shape {
                egui::Shape::Text(t) => out.push((
                    t.galley.job.text.clone(),
                    t.galley.elided,
                    t.galley.rect.translate(t.pos.to_vec2()),
                    clip,
                )),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, clip, out)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        window.open();
        let (mut reveal, mut reason) = (RevealSettings::default(), false);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1600.0, 1000.0));
        let mut seen_hint = false;
        let mut seen_key_reveal = false;
        for page in [SettingsPage::AccountLibraries, SettingsPage::Interface] {
            window.set_page(page);
            for _ in 0..3 {
                let out = crate::test_frame::run(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        window.show(
                            ui.ctx(),
                            &registry,
                            &mut reveal,
                            &mut reason,
                            &mut None,
                            &[],
                        );
                    },
                );
                let mut texts = Vec::new();
                for shape in &out.shapes {
                    collect(&shape.shape, shape.clip_rect, &mut texts);
                }
                for (text, elided, rect, clip) in &texts {
                    if text.contains("Placing a part copies it into the project") {
                        seen_hint = true;
                        assert!(!elided, "Libraries hint must not elide: {text}");
                        assert!(
                            rect.right() <= clip.right() - 4.0,
                            "Libraries hint clips right edge: rect={rect:?} clip={clip:?}"
                        );
                    }
                    if text.contains("to show the keys of what is on screen") {
                        seen_key_reveal = true;
                        assert!(!elided, "Key reveal text must not truncate: {text}");
                        assert!(
                            !text.contains("...") && !text.contains('…'),
                            "Key reveal text must not ellipsize: {text}"
                        );
                    }
                }
            }
        }
        assert!(seen_hint, "expected to observe Settings > Libraries hint");
        assert!(
            seen_key_reveal,
            "expected to observe Settings > Key reveal description"
        );
        Ok(())
    }

    /// Cross-page live search (`Search settings`) finds settings across all
    /// three rail groups (DESIGN, SERVICES, APP) using `settings_search`.
    #[test]
    fn cross_page_live_search_matches_design_services_and_app() {
        let design = search_settings("impedance");
        assert!(
            design
                .iter()
                .any(|e| e.page == SettingsPage::RulesFab && e.label == "Impedance tolerance"),
            "DESIGN match expected"
        );
        let services_ai = search_settings("sovereign");
        assert!(
            services_ai
                .iter()
                .any(|e| e.page == SettingsPage::Ai && e.label == "AI mode"),
            "SERVICES › AI match expected"
        );
        let services_e2ee = search_settings("recovery key");
        assert!(
            services_e2ee
                .iter()
                .any(|e| e.page == SettingsPage::AccountLibraries && e.label == "X25519 key"),
            "SERVICES › Account & libraries match expected"
        );
        let services_agents = search_settings("claude code");
        assert!(
            services_agents
                .iter()
                .any(|e| e.page == SettingsPage::NetworkAdvanced && e.label == "External agents"),
            "SERVICES › Network & advanced match expected"
        );
        let app_studio = search_settings("3d studio");
        assert!(
            app_studio
                .iter()
                .any(|e| e.page == SettingsPage::Interface && e.label == "3D studio backdrop"),
            "APP › Interface 3D studio match expected"
        );
        let app_reload = search_settings("auto-reload");
        assert!(
            app_reload.iter().any(
                |e| e.page == SettingsPage::Interface && e.label == "Auto-reload linked design"
            ),
            "APP › Interface auto-reload match expected"
        );
        let app_updates = search_settings("updates");
        assert!(
            app_updates.iter().any(|e| e.page == SettingsPage::Updates),
            "APP › Updates match expected"
        );
    }

    /// Every `SettingsSection` deep-link maps to the right rail page and opens
    /// the window cleanly.
    #[test]
    fn deep_linking_opens_mapped_rail_pages() {
        let mut window = SettingsWindow::default();
        for (section, expected) in [
            (SettingsSection::Rules, SettingsPage::RulesFab),
            (SettingsSection::Routing, SettingsPage::Routing),
            (SettingsSection::Production, SettingsPage::Production),
            (SettingsSection::Units, SettingsPage::UnitsLists),
            (SettingsSection::Lists, SettingsPage::UnitsLists),
            (SettingsSection::Ai, SettingsPage::Ai),
            (SettingsSection::Account, SettingsPage::AccountLibraries),
            (SettingsSection::Libraries, SettingsPage::AccountLibraries),
            (SettingsSection::Plugins, SettingsPage::Plugins),
            (SettingsSection::Network, SettingsPage::NetworkAdvanced),
            (SettingsSection::Advanced, SettingsPage::NetworkAdvanced),
            (SettingsSection::Interface, SettingsPage::Interface),
            (SettingsSection::Browser, SettingsPage::Interface),
            (SettingsSection::KeyReveal, SettingsPage::Interface),
            (SettingsSection::Keyboard, SettingsPage::Keyboard),
            (SettingsSection::Updates, SettingsPage::Updates),
            (SettingsSection::About, SettingsPage::About),
        ] {
            window.open_section(section);
            assert!(window.is_open());
            assert_eq!(window.page(), expected, "section {section:?}");
        }
    }

    /// All 12 Settings pages render cleanly in both Dark and Light themes
    /// without panicking.
    #[test]
    fn dark_and_light_themes_render_all_pages_without_panic() -> Result<(), String> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        window.open();
        let (mut reveal, mut reason) = (RevealSettings::default(), false);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let prev_dark = theme::is_dark();
        for dark in [true, false] {
            theme::set_dark(dark);
            for page in SettingsPage::ALL {
                window.set_page(page);
                for _ in 0..2 {
                    let out = crate::test_frame::run(
                        &ctx,
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ui| {
                            window.show(
                                ui.ctx(),
                                &registry,
                                &mut reveal,
                                &mut reason,
                                &mut None,
                                &[],
                            );
                        },
                    );
                    assert!(
                        !out.shapes.is_empty(),
                        "expected painted shapes for {page:?} (dark={dark})"
                    );
                }
            }
        }
        theme::set_dark(prev_dark);
        Ok(())
    }

    /// Settings › Updates displays current version + channel badge, relative
    /// "Last checked" timestamp, and the highlighted available-update banner
    /// with a "Review & update…" CTA that opens the Update window.
    #[test]
    fn settings_updates_page_shows_channel_last_checked_and_update_banner()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir()?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        window.open_section(SettingsSection::Updates);
        window.updates = UpdatesPage {
            automatic: true,
            can_check: true,
            status: "Last checked 12 minutes ago.".into(),
            current_version: "0.1.0-beta.2".into(),
            prerelease_channel: true,
            last_checked: "12 min ago".into(),
            available_version: Some("0.1.0-beta.3".into()),
            available_date: Some("2026-12-13".into()),
            available_prerelease: true,
            updates_in_place: true,
            changed: false,
            check_now: false,
            open_updater: false,
        };
        let (mut reveal, mut reason) = (RevealSettings::default(), false);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let prev_dark = theme::is_dark();

        for dark in [true, false] {
            theme::set_dark(dark);
            let mut texts = Vec::new();
            for _ in 0..2 {
                let out = crate::test_frame::run(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        window.show(
                            ui.ctx(),
                            &registry,
                            &mut reveal,
                            &mut reason,
                            &mut None,
                            &[],
                        );
                    },
                );
                texts.clear();
                fn collect_text(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
                    match shape {
                        egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                        egui::epaint::Shape::Vec(v) => {
                            for s in v {
                                collect_text(s, out);
                            }
                        }
                        _ => {}
                    }
                }
                for clipped in &out.shapes {
                    collect_text(&clipped.shape, &mut texts);
                }
            }
            let joined = texts.join("\n");
            assert!(
                joined.contains("0.1.0-beta.2"),
                "current version missing (dark={dark}): {joined}"
            );
            assert!(
                joined.contains("Pre-release"),
                "channel badge missing (dark={dark}): {joined}"
            );
            assert!(
                joined.contains("12 min ago"),
                "relative last checked missing (dark={dark}): {joined}"
            );
            assert!(
                joined.contains("Sparksmith 0.1.0-beta.3 is available"),
                "available update banner missing (dark={dark}): {joined}"
            );
            assert!(
                joined.contains("Released 2026-12-13"),
                "release date missing (dark={dark}): {joined}"
            );
            assert!(
                joined.contains("Review & update…"),
                "CTA button missing (dark={dark}): {joined}"
            );
        }
        theme::set_dark(prev_dark);

        // End-to-end check through App/Ax:
        // 1) Self-replaceable shape -> "Review & update…" and "install in place".
        // 2) Non-self-replaceable (Shape::Other) -> "Review & download…" and "available to download".
        let mut ax = super::super::ax_harness::Ax::new(super::super::Workspace::Schematic)?;
        let release = sparksmith_update::release::Release {
            tag: "v9.9.9-beta.1".into(),
            version: sparksmith_update::release::parse_version("9.9.9-beta.1")
                .ok_or("valid version")?,
            prerelease: true,
            name: "Sparksmith v9.9.9-beta.1".into(),
            notes: "## Highlights\n- Faster routing".into(),
            published_at: Some("2026-12-13".into()),
            page: format!("{}/tag/v9.9.9-beta.1", sparksmith_update::RELEASES_PAGE),
            assets: Vec::new(),
        };
        ax.app
            .updater
            .set_shape_for_test(sparksmith_update::install::Shape::Folder(
                std::path::PathBuf::from("/opt/sparksmith"),
            ));
        ax.app.updater.release_for_test(release.clone());
        ax.app.updater.close();
        ax.app
            .settings_window
            .open_section(SettingsSection::Updates);
        ax.settle();
        assert!(
            ax.has(egui::Role::Button, "Review & update…"),
            "expected Review & update… button for self-replaceable build: {}",
            ax.dump()
        );
        ax.button("Review & update…")?;
        ax.settle();
        assert!(
            ax.app.updater.is_open(),
            "clicking Review & update… must open the Update window"
        );

        // Non-self-replaceable build (Shape::Other): wording aligns with manual download.
        ax.app.updater.close();
        ax.app
            .updater
            .set_shape_for_test(sparksmith_update::install::Shape::Other);
        ax.app
            .settings_window
            .open_section(SettingsSection::Updates);
        ax.settle();
        assert!(
            ax.has(egui::Role::Button, "Review & download…"),
            "expected Review & download… button for manual-download build: {}",
            ax.dump()
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("available to download")),
            "expected 'available to download' banner wording: {:?}",
            ax.texts
        );
        assert!(
            !ax.texts.iter().any(|t| t.contains("install in place")),
            "manual-download build must not claim 'install in place': {:?}",
            ax.texts
        );
        Ok(())
    }

    /// P2-7: Installed-version "Pre-release" chip stays compact (does not stretch to full row height).
    #[test]
    fn settings_updates_installed_chip_stays_compact_height()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir()?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        window.open_section(SettingsSection::Updates);
        window.updates = UpdatesPage {
            automatic: true,
            can_check: true,
            status: "Up to date".into(),
            current_version: "0.1.0-beta.2".into(),
            prerelease_channel: true,
            last_checked: "Just now".into(),
            available_version: Some("0.1.0-beta.3".into()),
            available_date: Some("2026-12-13".into()),
            available_prerelease: true,
            updates_in_place: false,
            changed: false,
            check_now: false,
            open_updater: false,
        };
        let (mut reveal, mut reason) = (RevealSettings::default(), false);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        let mut chip_heights = Vec::new();
        for _ in 0..2 {
            let out = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    window.show(
                        ui.ctx(),
                        &registry,
                        &mut reveal,
                        &mut reason,
                        &mut None,
                        &[],
                    );
                },
            );
            chip_heights.clear();
            let warning_bg = ChipTone::Warning.style(&Tokens::get()).fill;
            fn collect_chips(shape: &egui::epaint::Shape, fill: egui::Color32, out: &mut Vec<f32>) {
                match shape {
                    egui::epaint::Shape::Rect(r) if r.fill == fill => {
                        out.push(r.rect.height());
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            collect_chips(s, fill, out);
                        }
                    }
                    _ => {}
                }
            }
            for c in &out.shapes {
                collect_chips(&c.shape, warning_bg, &mut chip_heights);
            }
        }
        assert!(
            chip_heights.len() >= 2,
            "expected both banner and installed-version Pre-release chips, found {chip_heights:?}"
        );
        for h in &chip_heights {
            assert!(
                *h <= 26.0,
                "Pre-release chip height {h:.1} px stretched too tall (heights={chip_heights:?})"
            );
        }
        Ok(())
    }

    #[test]
    fn interface_and_viewport_3d_persist_in_settings_json_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::library_sources::LibrarySources;
        use sparksmith_io::settings::{
            InterfaceSettings, ThemePreference, UserDirs, Viewport3dSettings, read_settings,
        };
        let dir = tempfile::tempdir()?;
        let dirs = UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let mut sources = LibrarySources::new(Some(dirs.clone()));
        let want_interface = InterfaceSettings {
            auto_reload_linked_design: false,
            theme: ThemePreference::Light,
        };
        let want_viewport = Viewport3dSettings {
            backdrop: StudioBackdrop::DarkCad.slug().to_owned(),
            studio_preset: StudioPreset::Contrast.slug().to_owned(),
        };
        sources.set_interface_settings(want_interface);
        sources.set_viewport_3d_settings(want_viewport.clone());
        sources.wait()?;
        assert_eq!(sources.problem(), None);

        let reloaded = LibrarySources::new(Some(dirs.clone()));
        assert_eq!(reloaded.interface_settings(), want_interface);
        assert_eq!(reloaded.viewport_3d_settings(), &want_viewport);

        let on_disk = read_settings(&dirs.settings_path())?;
        assert_eq!(on_disk.interface, want_interface);
        assert_eq!(on_disk.viewport_3d, want_viewport);

        // Zero legacy sidecar files created.
        assert!(!dirs.config.join("interface-prefs.json").exists());
        assert!(!dirs.config.join("viewport-3d.json").exists());
        Ok(())
    }

    /// Regression: Settings modal keeps enough height on short tabs (`Rules & fab`,
    /// `About`) so the bottom `About` entry in the left category rail is never
    /// clipped below the fold.
    #[test]
    fn settings_modal_short_tabs_do_not_clip_about_in_left_nav()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let config = tempfile::tempdir()?;
        let mut window = SettingsWindow {
            ai: super::super::settings_ai::AiPage::at(config.path().to_path_buf()),
            ..SettingsWindow::default()
        };
        let (mut reveal, mut reason) = (RevealSettings::default(), false);

        for (size, section) in [
            (egui::vec2(1280.0, 800.0), SettingsSection::Rules),
            (egui::vec2(1280.0, 800.0), SettingsSection::About),
            (egui::vec2(1380.0, 900.0), SettingsSection::Rules),
            (egui::vec2(1380.0, 900.0), SettingsSection::About),
        ] {
            window.open_section(section);
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, size);
            let mut out = None;
            for _ in 0..2 {
                out = Some(crate::test_frame::run(
                    &ctx,
                    egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    },
                    |ui| {
                        window.show(
                            ui.ctx(),
                            &registry,
                            &mut reveal,
                            &mut reason,
                            &mut None,
                            &[],
                        );
                    },
                ));
            }
            let out = out.ok_or("missing frame output")?;
            let mut about_hits: Vec<(egui::Rect, egui::Rect)> = Vec::new();
            fn collect_text(
                clip: egui::Rect,
                shape: &egui::epaint::Shape,
                out: &mut Vec<(egui::Rect, egui::Rect)>,
            ) {
                match shape {
                    egui::epaint::Shape::Text(t) if t.galley.text() == "About" => {
                        let rect = egui::Rect::from_min_size(t.pos, t.galley.size());
                        out.push((rect, clip));
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            collect_text(clip, s, out);
                        }
                    }
                    _ => {}
                }
            }
            for c in &out.shapes {
                collect_text(c.clip_rect, &c.shape, &mut about_hits);
            }
            // The left-rail "About" nav row is the leftmost "About" text.
            let (nav_rect, clip_rect) = about_hits
                .into_iter()
                .min_by(|a, b| a.0.left().total_cmp(&b.0.left()))
                .ok_or_else(|| format!("left-nav 'About' missing on {section:?} at {size:?}"))?;
            assert!(
                nav_rect.top() >= clip_rect.top() && nav_rect.bottom() <= clip_rect.bottom(),
                "left-nav 'About' ({nav_rect:?}) clipped by {clip_rect:?} on {section:?} at {size:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn sync01_and_sync03_e2ee_settings_show_recovery_and_confirmed_rotation()
    -> Result<(), Box<dyn std::error::Error>> {
        fn collect_all_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect_all_texts(s, out);
                    }
                }
                _ => {}
            }
        }

        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));

        // 1. When no key exists, "Initialize E2EE Key…" is offered; neither
        //    "Show Recovery Key" nor "Rotate E2EE Key…" is rendered.
        let mut page = LibrariesPage {
            e2ee_fingerprint: None,
            ..Default::default()
        };
        let out_empty = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                e2ee_keys_card(ui, &mut page);
            },
        );
        let mut texts_empty = Vec::new();
        for c in &out_empty.shapes {
            collect_all_texts(&c.shape, &mut texts_empty);
        }
        assert!(
            texts_empty
                .iter()
                .any(|t| t.contains("Initialize E2EE Key")),
            "expected Initialize E2EE Key button when uninitialized: {texts_empty:?}"
        );
        assert!(
            !texts_empty.iter().any(|t| t.contains("Show Recovery Key")),
            "must not show Show Recovery Key when uninitialized: {texts_empty:?}"
        );
        assert!(
            !texts_empty.iter().any(|t| t.contains("Rotate E2EE Key")),
            "must not show Rotate E2EE Key when uninitialized: {texts_empty:?}"
        );

        // 2. When a key exists, "Show Recovery Key" (SYNC-03) and safe
        //    "Rotate E2EE Key…" (SYNC-01) are offered, and the legacy one-click
        //    "Rotate / New E2EE Key" button is never shown.
        page.e2ee_fingerprint = Some("AB12:CD34:EF56:7890".into());
        page.e2ee_archived_count = 2;
        let out_existing = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                e2ee_keys_card(ui, &mut page);
            },
        );
        let mut texts_existing = Vec::new();
        for c in &out_existing.shapes {
            collect_all_texts(&c.shape, &mut texts_existing);
        }
        assert!(
            !texts_existing
                .iter()
                .any(|t| t.contains("Rotate / New E2EE Key")),
            "SYNC-01: must NOT render legacy one-click Rotate / New E2EE Key button: {texts_existing:?}"
        );
        assert!(
            !texts_existing
                .iter()
                .any(|t| t.contains("Initialize E2EE Key")),
            "SYNC-01: must NOT render Initialize E2EE Key button when key exists: {texts_existing:?}"
        );
        assert!(
            texts_existing
                .iter()
                .any(|t| t.contains("Show Recovery Key")),
            "SYNC-03: expected Show Recovery Key button when key exists: {texts_existing:?}"
        );
        assert!(
            texts_existing.iter().any(|t| t.contains("Rotate E2EE Key")),
            "SYNC-01: expected safe Rotate E2EE Key… button when key exists: {texts_existing:?}"
        );
        assert!(
            texts_existing
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("re-wraps")),
            "SYNC-01: expected note explaining project key re-wrapping: {texts_existing:?}"
        );
        assert!(
            texts_existing
                .iter()
                .any(|t| t.contains("2 previous keys archived")),
            "SYNC-01: expected archived key count in X25519 key row: {texts_existing:?}"
        );
        assert!(
            !page.e2ee_rotate_confirmed,
            "opening card must never auto-confirm rotation"
        );

        // 3. Confirmation modal explains re-wrap, local archive for read-only
        //    projects, and new Recovery Key display before rotation runs.
        //    Run two frames because `egui::Window` sizes on pass 1 and paints
        //    its body on pass 2.
        page.e2ee_rotate_confirm_open = true;
        let _warmup = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                e2ee_rotate_confirm_modal(ui.ctx(), &mut page);
            },
        );
        let out_confirm = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                e2ee_rotate_confirm_modal(ui.ctx(), &mut page);
            },
        );
        let mut texts_confirm = Vec::new();
        for c in &out_confirm.shapes {
            collect_all_texts(&c.shape, &mut texts_confirm);
        }
        assert!(
            texts_confirm
                .iter()
                .any(|t| t.contains("Rotate & Re-wrap Projects")),
            "expected Rotate & Re-wrap Projects confirmation action: {texts_confirm:?}"
        );
        assert!(
            texts_confirm.iter().any(|t| t.contains("Cancel")),
            "expected Cancel button in rotation confirmation modal: {texts_confirm:?}"
        );
        assert!(
            texts_confirm
                .iter()
                .any(|t| t.to_ascii_lowercase().contains("archived locally")),
            "expected confirmation modal to explain local archive keeps read-only projects readable: {texts_confirm:?}"
        );
        assert!(
            texts_confirm.iter().any(|t| t.contains("Recovery Key")),
            "expected confirmation modal to mention new Recovery Key: {texts_confirm:?}"
        );
        Ok(())
    }

    #[test]
    fn f9_command_search_counts_all_matches_discloses_limit_and_reveals_ninth_command()
    -> Result<(), Box<dyn std::error::Error>> {
        fn collect_all_texts(shape: &egui::epaint::Shape, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect_all_texts(s, out);
                    }
                }
                _ => {}
            }
        }

        let registry = Registry::standard();
        // Pick a broad command query with <= 2 setting matches so the Keyboard
        // shortcuts section is immediately visible inside the ScrollArea viewport.
        let query = [
            "select", "delete", "zoom", "place", "move", "wire", "view", "add", "e",
        ]
        .into_iter()
        .find(|q| {
            let cmd_count = registry
                .commands()
                .iter()
                .filter(|c| Registry::bindable(c) && matches(&registry, c, q))
                .count();
            search_settings(q).len() <= 2 && cmd_count > 8
        })
        .ok_or("expected a command query matching >8 bindable commands and <=2 settings")?;
        let all_cmds: Vec<&Command> = registry
            .commands()
            .iter()
            .filter(|c| Registry::bindable(c) && matches(&registry, c, query))
            .collect();
        assert!(
            all_cmds.len() > 8,
            "expected broad query to match >8 bindable commands, got {}",
            all_cmds.len()
        );
        let ninth_title = all_cmds[8].title.clone();
        let expected_total = search_settings(query).len() + all_cmds.len();

        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut win = SettingsWindow::default();
        win.open();
        win.search = query.to_owned();
        let mut reveal = RevealSettings::default();
        let mut waiver = false;
        let mut profile = None;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 1200.0));

        // Frame 1 & 2: truncated view shows full total match count + "Showing 8 of N commands" + "Show all".
        let mut texts = Vec::new();
        for _ in 0..2 {
            let out = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    win.show(
                        ui.ctx(),
                        &registry,
                        &mut reveal,
                        &mut waiver,
                        &mut profile,
                        &[],
                    );
                },
            );
            texts.clear();
            for c in &out.shapes {
                collect_all_texts(&c.shape, &mut texts);
            }
        }
        let expected_crumb = format!("{expected_total} matches");
        let expected_limit_note = format!("Showing 8 of {} commands", all_cmds.len());
        assert!(
            texts.iter().any(|t| t == &expected_crumb),
            "expected full match count {expected_crumb:?} in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == &expected_limit_note),
            "expected limit disclosure {expected_limit_note:?} in {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Show all"),
            "expected Show all toggle in {texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t == &ninth_title),
            "9th command {ninth_title:?} should be hidden before Show all"
        );

        // Reveal all commands: 9th command is now present and "Show fewer" is offered.
        win.search_show_all_commands = true;
        let out_all = crate::test_frame::run(
            &ctx,
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                win.show(
                    ui.ctx(),
                    &registry,
                    &mut reveal,
                    &mut waiver,
                    &mut profile,
                    &[],
                );
            },
        );
        let mut texts_all = Vec::new();
        for c in &out_all.shapes {
            collect_all_texts(&c.shape, &mut texts_all);
        }
        assert!(
            texts_all.iter().any(|t| t == &ninth_title),
            "9th command {ninth_title:?} must be revealed after Show all: {texts_all:?}"
        );
        assert!(
            texts_all
                .iter()
                .any(|t| t == &format!("Showing all {} commands", all_cmds.len())),
            "expected expanded count label in {texts_all:?}"
        );
        assert!(
            texts_all.iter().any(|t| t == "Show fewer"),
            "expected Show fewer toggle in {texts_all:?}"
        );
        Ok(())
    }

    #[test]
    fn f20_settings_backdrop_scrim_paints_strictly_under_settings_dialog()
    -> Result<(), Box<dyn std::error::Error>> {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let registry = Registry::standard();
        let mut win = SettingsWindow::default();
        win.open_section(SettingsSection::Ai);
        let mut reveal = RevealSettings::default();
        let mut waiver = false;
        let mut profile = None;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));

        let mut last_out = None;
        for _ in 0..2 {
            last_out = Some(crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    win.show(
                        ui.ctx(),
                        &registry,
                        &mut reveal,
                        &mut waiver,
                        &mut profile,
                        &[],
                    );
                },
            ));
        }
        let out = last_out.ok_or("missing output")?;

        fn has_fullscreen_scrim(shape: &egui::epaint::Shape, screen: egui::Rect) -> bool {
            match shape {
                egui::epaint::Shape::Rect(r) => {
                    r.rect == screen && r.fill.a() > 0 && r.fill.a() < 200
                }
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| has_fullscreen_scrim(s, screen)),
                _ => false,
            }
        }
        fn has_text(shape: &egui::epaint::Shape, needle: &str) -> bool {
            match shape {
                egui::epaint::Shape::Text(t) => t.galley.text() == needle,
                egui::epaint::Shape::Vec(v) => v.iter().any(|s| has_text(s, needle)),
                _ => false,
            }
        }

        let scrim_idx = out
            .shapes
            .iter()
            .position(|c| has_fullscreen_scrim(&c.shape, screen))
            .ok_or("expected backdrop scrim shape")?;
        let settings_text_idx = out
            .shapes
            .iter()
            .position(|c| has_text(&c.shape, "Settings"))
            .ok_or("expected Settings title text shape")?;
        assert!(
            scrim_idx < settings_text_idx,
            "backdrop scrim (idx {scrim_idx}) must paint BEFORE Settings dialog text (idx {settings_text_idx}), never on top of it"
        );
        Ok(())
    }
}
