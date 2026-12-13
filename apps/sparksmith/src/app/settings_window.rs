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
use crate::online_library::AccountAction;
use sparksmith_io::settings::{HOLD_MS_RANGE, RevealSettings};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::{ui_kit, ui_kit::Button};

const MAX_FILTER: usize = 128;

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
    /// The AI section (Settings › AI), read when the window opens.
    pub ai: super::settings_ai::AiPage,
    /// The Libraries section: the app sets it before [`Self::show`] and
    /// applies it when `changed`.
    pub libraries: LibrariesPage,
    /// The Updates section: the app sets it before [`Self::show`] and
    /// applies it after.
    pub updates: UpdatesPage,
    pub routing_prior: RoutingPriorPage,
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

/// Settings › Updates: the automatic check and Check now.
#[derive(Clone, Debug, Default)]
pub(crate) struct UpdatesPage {
    /// Check for updates automatically.
    pub automatic: bool,
    /// This build checks at all (a release package, or a feed).
    pub can_check: bool,
    /// The last check, or why there is none.
    pub status: String,
    /// The switch changed this frame.
    pub changed: bool,
    /// Check now was pressed this frame.
    pub check_now: bool,
}

/// Settings › Libraries: the online parts registry, off until turned on.
#[derive(Clone, Debug, Default)]
pub(crate) struct LibrariesPage {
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
    /// Input field for importing a 24-word or `SSK1-...` Recovery Key into the OS keychain.
    pub e2ee_import_input: String,
    /// Status/error message for E2EE key actions.
    pub e2ee_note: Option<(String, bool)>,
    /// User clicked "Initialize E2EE Key…" in Settings › Libraries.
    pub e2ee_init_requested: bool,
    /// User clicked "Import Recovery Key" in Settings › Libraries.
    pub e2ee_import_requested: bool,
}

impl Default for SettingsWindow {
    fn default() -> Self {
        Self {
            open: false,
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
            ai: Default::default(),
            libraries: LibrariesPage::default(),
            updates: UpdatesPage::default(),
            routing_prior: RoutingPriorPage::default(),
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

    /// Draw the window while open. Returns what to do with the keymap,
    /// whether the reveal settings changed, whether the waiver-reason
    /// setting changed and whether the default fab profile changed.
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
        let mut action = None;
        let mut reveal_changed = false;
        let mut waiver_changed = false;
        let mut profile_changed = false;
        let profiles = self.profiles.get_or_insert_with(profile_choices).clone();
        let closed = ui_kit::Window::new(egui::Id::unique("app-settings"), "settings", "Settings")
            .show_body(ctx, |ui| {
                super::help_sheet::region(ui, ui.max_rect(), "panel/settings", 2);
                kit::section(ui, "settings-rules", "Rules", true, None, |ui| {
                    profile_changed = super::help_sheet::setting(
                        ui,
                        "setting/default_rule_profile",
                        "Default fab profile",
                        |ui| kit::choice_row(ui, "Default fab profile", default_profile, &profiles),
                    );
                    kit::hint(
                        ui,
                        "A new board starts with this profile",
                        "Profiles are files with a stated source; import one in a board's \
                         Design rules (Your profiles › Import…).",
                    );
                    match &mut self.impedance_tolerance {
                        Ok(pct) => {
                            self.impedance_changed = super::help_sheet::setting(
                                ui,
                                "setting/impedance_tolerance_pct",
                                "Impedance tolerance",
                                |ui| {
                                    kit::number_row(
                                        ui,
                                        "Impedance tolerance",
                                        pct,
                                        "%",
                                        sparksmith_core::rules::signal::TOLERANCE_RANGE,
                                    )
                                },
                            );
                            kit::hint(
                                ui,
                                "Checks impedance targets whose net class states no tolerance",
                                "A net class's own tolerance wins. Use your fabricator's \
                                 stated controlled-impedance tolerance.",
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
                kit::section(ui, "settings-routing", "Routing", true, None, |ui| {
                    routing_prior_rows(ui, &mut self.routing_prior);
                });
                kit::section(ui, "settings-libraries", "Libraries", true, None, |ui| {
                    libraries_rows(ui, &mut self.libraries);
                });
                kit::section(ui, "settings-production", "Production", true, None, |ui| {
                    waiver_changed = super::help_sheet::setting(
                        ui,
                        "setting/require_waiver_reason",
                        "Require a reason to waive errors",
                        |ui| {
                            kit::check_row(
                                ui,
                                "Require a reason to waive errors",
                                require_waiver_reason,
                            )
                        },
                    );
                });
                if self.ai.wants_focus() {
                    // Connect a model…: AI's Connection opens at the top.
                    kit::open_section(ui, "settings-ai");
                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                }
                kit::section(ui, "settings-ai", "AI", true, None, |ui| {
                    self.ai.ui(ui);
                });
                kit::section(ui, "settings-plugins", "Plugins", true, None, |ui| {
                    self.ai.plugins(ui);
                });
                kit::section(ui, "settings-network", "Network", false, None, |ui| {
                    self.network_changed = self.ai.network(ui);
                });
                kit::section(ui, "settings-lists", "Lists", true, None, |ui| {
                    self.lists_changed = lists_rows(ui, &mut self.lists);
                });
                kit::section(ui, "settings-browser", "Browser", true, None, |ui| {
                    self.lists_changed |= browser_rows(ui, &mut self.lists);
                });
                kit::section(ui, "settings-units", "Units", true, None, |ui| {
                    units_rows(ui)
                });
                kit::section(ui, "settings-reveal", "Key reveal", true, None, |ui| {
                    reveal_changed |= reveal_rows(ui, reveal);
                });
                kit::section(ui, "settings-keyboard", "Keyboard", true, None, |ui| {
                    action = self.keyboard(ui, registry, unapplied);
                });
                kit::section(ui, "settings-updates", "Updates", true, None, |ui| {
                    updates_rows(ui, &mut self.updates);
                });
                // macOS has it in the app menu too.
                kit::section(ui, "settings-about", "About", true, None, |ui| {
                    let version = crate::build_info::version();
                    kit::value_row(ui, "Version", &version);
                    kit::value_row(ui, "Website", sparksmith_core::product::WEBSITE);
                    kit::note(
                        ui,
                        "AGPL-3.0-only Open Source (commercial license also available). Designs \
                         you create are 100% yours under any licence you choose. Built on \
                         Solidcraft's engine. The licences and notices of everything in it come \
                         with the package.",
                    );
                });
            });
        if closed {
            self.open = false;
            self.recording = None;
            self.pending = None;
        }
        (action, reveal_changed, waiver_changed, profile_changed)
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
/// Settings › Updates: the automatic check, Check now, and what a check
/// sends.
fn updates_rows(ui: &mut egui::Ui, page: &mut UpdatesPage) {
    if page.can_check {
        page.changed |= kit::check(ui, "Check for updates automatically", &mut page.automatic);
    }
    kit::note(ui, &page.status);
    kit::actions(ui, |ui| {
        if ui_kit::button(ui, "Check now", Button::Enabled(true)).clicked() {
            page.check_now = true;
        }
    });
    kit::hint(
        ui,
        "A check is one request to GitHub, naming nothing about you",
        "It asks GitHub for the list of Sparksmith's releases, at each start and once a day while Sparksmith is open, and compares it with this version on your computer. It sends no version, no identifier and nothing about your designs. Help › Check for updates… checks at any time, with this off too.",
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
    let mut changed = super::help_sheet::setting(
        ui,
        "setting/keyboard.reveal.hold_badges",
        "Hold to show keys",
        |ui| {
            kit::check_row(
                ui,
                &format!("Hold {command} to show the keys of what is on screen"),
                &mut reveal.hold_badges,
            )
        },
    );
    let mut ms = f64::from(reveal.hold_ms);
    let range = f64::from(*HOLD_MS_RANGE.start())..=f64::from(*HOLD_MS_RANGE.end());
    if super::help_sheet::setting(ui, "setting/keyboard.reveal.hold_ms", "Hold for", |ui| {
        kit::number_row(ui, "Hold for", &mut ms, "ms", range)
    }) {
        let ms = ms.round().clamp(
            f64::from(*HOLD_MS_RANGE.start()),
            f64::from(*HOLD_MS_RANGE.end()),
        );
        // In range by the clamp; the cast keeps the whole milliseconds.
        let ms = ms as u32;
        changed |= ms != reveal.hold_ms;
        reveal.hold_ms = ms;
    }
    changed |=
        super::help_sheet::setting(ui, "setting/keyboard.reveal.key_tips", "Key tips", |ui| {
            kit::check_row(
                ui,
                &format!("Tap {alt} for key tips on the ribbon"),
                &mut reveal.key_tips,
            )
        });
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

    pub(super) fn open_system_windows(&self) -> [bool; 13] {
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
        ]
    }

    /// One system window at a time, the newest; Esc closes it unless a
    /// key is being recorded in Settings.
    pub(super) fn system_windows(&mut self, ctx: &egui::Context) {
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
        ];
    }

    /// Settings › Libraries from the user settings and the running registry.
    fn libraries_page(&mut self) {
        use crate::online_library::OnlineStatus;
        let page = &mut self.settings_window.libraries;
        page.changed = false;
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
        if self.settings_window.open {
            page.e2ee_fingerprint = sparksmith_assist::e2ee::keychain_load_keypair(&page.url)
                .ok()
                .flatten()
                .map(|kp| kp.fingerprint());
        }
        page.e2ee_init_requested = false;
        page.e2ee_import_requested = false;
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

    /// The Settings window while open.
    pub(super) fn settings(&mut self, ctx: &egui::Context) {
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
        self.settings_window.updates = super::settings_window::UpdatesPage {
            automatic: updates.automatic,
            can_check: self.updater.available(),
            status: self.updater.status_line(updates),
            changed: false,
            check_now: false,
        };
        self.libraries_page();
        let reg_url = self.sources.registry_setting().url;
        let account_view = self.settings_window.libraries.account.clone();
        let may_sign_in = self.settings_window.libraries.may_sign_in;
        self.settings_window
            .ai
            .set_account(reg_url, account_view, may_sign_in);
        self.ask_account_ai_preferences(ctx);
        let (action, reveal_changed, waiver_changed, profile_changed) = self.settings_window.show(
            ctx,
            &self.registry,
            &mut keyboard.reveal,
            &mut require_reason,
            &mut default_profile,
            &self.keymap_problems,
        );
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
        let ai_account_action = self.settings_window.ai.take_account_action();
        if let Some(chosen) = self.settings_window.ai.take_ai_mode_change() {
            self.assistant.conversation.ai_privacy_mode = chosen;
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
        if want_e2ee_import {
            let url = self.sources.registry_setting().url;
            let raw = std::mem::take(&mut self.settings_window.libraries.e2ee_import_input);
            match sparksmith_assist::e2ee::AccountKeypair::from_recovery_key(&raw) {
                Ok(kp) => match sparksmith_assist::e2ee::keychain_store_keypair(&url, &kp) {
                    Ok(()) => {
                        let fp = kp.fingerprint();
                        let wire = kp.to_wire_public_keys(None);
                        std::thread::spawn(move || {
                            if let Some(c) =
                                sparksmith_assist::e2ee::HubE2eeClient::from_keychain_optional(&url)
                            {
                                let _ = c.put_account_keys(&wire);
                            }
                        });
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
    let mut changed = super::help_sheet::setting(ui, "setting/lists.density", "Rows", |ui| {
        kit::choice_row(
            ui,
            "Rows",
            &mut lists.density,
            &[
                (ListDensity::Compact, "Compact".to_owned()),
                (ListDensity::Comfortable, "Comfortable".to_owned()),
            ],
        )
    });
    changed |= super::help_sheet::setting(ui, "setting/lists.reduced_motion", "Motion", |ui| {
        kit::choice_row(
            ui,
            "Motion",
            &mut lists.reduced_motion,
            &[
                (None, "As the system".to_owned()),
                (Some(false), "Full".to_owned()),
                (Some(true), "Reduced".to_owned()),
            ],
        )
    });
    changed
}

/// The Browser section: whether components are grouped by category.
/// Returns whether it changed.
fn browser_rows(ui: &mut egui::Ui, lists: &mut sparksmith_io::settings::ListSettings) -> bool {
    let mut grouped = !lists.flat_components;
    let changed = super::help_sheet::setting(
        ui,
        "setting/lists.flat_components",
        "Group components by category",
        |ui| kit::check_row(ui, "Group components by category", &mut grouped),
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

/// The online library: on or off, its URL, how it stands.
fn libraries_rows(ui: &mut egui::Ui, page: &mut LibrariesPage) {
    page.changed |= super::help_sheet::setting(
        ui,
        "setting/registries.enabled",
        "Search the online library",
        |ui| kit::check_row(ui, "Search the online library", &mut page.enabled),
    );
    let field = super::help_sheet::setting(ui, "setting/registries.url", "Online library", |ui| {
        kit::checked_text_row(
            ui,
            "Online library",
            &mut page.url,
            sparksmith_io::settings::DEFAULT_REGISTRY_URL,
            page.error.is_some(),
        )
    });
    page.editing = field.has_focus();
    if field.lost_focus() {
        page.changed = true;
    }
    if let Some(error) = &page.error {
        kit::field_error(ui, &field, error, true);
    }
    if let Some((status, action)) = &page.index {
        let (label, action) = match action {
            AccountAction::StopIndex => ("Stop", AccountAction::StopIndex),
            _ => ("Try again", AccountAction::ReadIndex),
        };
        if kit::summary_row(ui, status, Some(label)) {
            page.account_action = Some(action);
        }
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
    }
    if let Some(view) = &page.account {
        page.account_action =
            account_rows(ui, view, page.may_sign_in).or(page.account_action.take());
    }
    if let Some((registry, parts)) = &page.my_parts {
        page.account_action = my_parts_rows(ui, registry, parts, page.confirm.as_ref())
            .or(page.account_action.take());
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
    }
    kit::section(
        ui,
        "settings-e2ee-keys",
        "Zero-Knowledge E2EE Keys (OS Keychain)",
        false,
        None,
        |ui| {
            kit::value_row(
                ui,
                "X25519 key",
                page.e2ee_fingerprint
                    .as_deref()
                    .unwrap_or("Not initialized"),
            );
            kit::actions(ui, |ui| {
                let label = if page.e2ee_fingerprint.is_some() {
                    "Rotate / New E2EE Key…"
                } else {
                    "Initialize E2EE Key…"
                };
                if ui_kit::button(ui, label, Button::Normal).clicked() {
                    page.e2ee_init_requested = true;
                }
            });
            kit::text_row(ui, "Recovery Key", &mut page.e2ee_import_input);
            kit::actions(ui, |ui| {
                let can_import = !page.e2ee_import_input.trim().is_empty();
                if ui_kit::button(ui, "Import Recovery Key", Button::Enabled(can_import)).clicked()
                {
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
        },
    );
    kit::hint(
        ui,
        "Placing a part copies it into the project; nothing needs the network later",
        "Online rows come after your project and library folders and say whether a person \
         reviewed them. The URL can name a registry on this computer instead.",
    );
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

fn units_rows(ui: &mut egui::Ui) {
    kit::value_row(ui, "Lengths", "Millimetres");
    kit::note(ui, UNITS_NOTE);
}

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
    page.changed |= super::help_sheet::setting(
        ui,
        "setting/routing_prior.enabled",
        "Learned Routing Prior (GPU)",
        |ui| {
            let mut toggled = false;
            ui.horizontal(|ui| {
                toggled = ui
                    .checkbox(&mut page.enabled, "Learned Routing Prior (GPU)")
                    .changed();
                let (pill_level, pill_text) = if !page.enabled {
                    (None, "Off")
                } else if page.installed {
                    (Some(kit::severity::Level::Ok), "Model ready")
                } else {
                    (Some(kit::severity::Level::Warning), "No model")
                };
                kit::status_chip(ui, pill_level, pill_text);
            });
            toggled
        },
    );
    page.changed |= kit::slider_row(ui, "Prior strength", &mut page.strength, 0.0..=1.0, |v| {
        format!("{v:.2}")
    });
    page.strength = page.strength.clamp(0.0, 1.0);
    let mut browse = false;
    let folder = kit::row(ui, "Model folder", |ui| {
        let t = sparksmith_ui::theme::Tokens::get();
        let browse_w = 72.0;
        let field_w = (ui.available_width() - browse_w - t.space_4).max(40.0);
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
        let picking = page.pending_pick.is_some();
        if ui_kit::button(ui, "Browse…", ui_kit::Button::Enabled(!picking))
            .on_hover_text("Choose a folder containing model.json")
            .clicked()
        {
            browse = true;
        }
        resp
    });
    if folder.lost_focus() || (folder.changed() && !folder.has_focus()) {
        page.changed = true;
    }
    if browse {
        let (tx, rx) = std::sync::mpsc::channel();
        let wake = ui.ctx().clone();
        let start = if page.folder.trim().is_empty() {
            std::path::PathBuf::from(&page.default_folder)
        } else {
            std::path::PathBuf::from(page.folder.trim())
        };
        page.pending_pick = Some(rx);
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new();
            if start.is_dir() {
                dialog = dialog.set_directory(&start);
            }
            let _ = tx.send(dialog.pick_folder());
            wake.request_repaint();
        });
    }
    kit::hint(
        ui,
        "Auto: SparkRoute uses the model when one is installed",
        &format!(
            "Empty folder: {}. A new model.json, weights or prior-tuning.json there \
             takes effect on the next autoroute. Without a GPU or a model, routing is classical.",
            page.default_folder
        ),
    );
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
        let center = ctx
            .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
            .map_or(screen.center(), |r| r.center());
        let wheel = egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -400.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        };
        for _ in 0..30 {
            frame(vec![egui::Event::PointerMoved(center), wheel.clone()]);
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

    /// GUI-10: Settings › Libraries hint text and Key reveal checkbox label
    /// must wrap cleanly without elision or right-edge scrollbar clipping at
    /// default Settings width.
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
        let wheel = egui::Event::MouseWheel {
            source: egui::MouseWheelSource::Unknown,
            unit: egui::MouseWheelUnit::Point,
            delta: egui::vec2(0.0, -240.0),
            modifiers: egui::Modifiers::NONE,
            phase: egui::TouchPhase::Move,
        };
        for step in 0..16 {
            let center = ctx
                .memory(|m| m.area_rect(egui::Id::unique("app-settings")))
                .map_or(screen.center(), |r| r.center());
            let events = if step == 0 {
                vec![]
            } else {
                vec![egui::Event::PointerMoved(center), wheel.clone()]
            };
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
                    assert!(!elided, "Key reveal checkbox must not truncate: {text}");
                    assert!(
                        !text.contains("...") && !text.contains('…'),
                        "Key reveal checkbox must not ellipsize: {text}"
                    );
                }
            }
        }
        assert!(seen_hint, "expected to observe Settings > Libraries hint");
        assert!(
            seen_key_reveal,
            "expected to observe Settings > Key reveal checkbox label"
        );
        Ok(())
    }
}
