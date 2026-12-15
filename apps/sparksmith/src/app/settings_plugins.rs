//! Settings › Plugins (`docs/assistant-panel.md` §6.4): every installed
//! workflow, shipped or the person's copy (with its folder), its version
//! and whether it can run here or why not; and for each plugin (a workflow
//! with its own module) the limits its runs are held to: the most steps
//! and the most content kept. They are the person's, stored by plugin id in
//! `<config>/assist/settings.json` beside Settings › AI's, written at once
//! and checked first; a plugin not set runs under the defaults. A plugin's
//! own files have no place for them. Nothing here installs, removes or
//! turns a plugin off.
use super::{State, number_u64};
use crate::kit;
use sparksmith_assist::settings::{PLUGIN_CONTENT_MIB_RANGE, PLUGIN_STEPS_RANGE, PluginLimits};
use sparksmith_assist::workflow::{Listed, Source};

/// The page's rows; a changed limit is checked and saved at once.
pub(super) fn plugins(ui: &mut egui::Ui, state: &mut State) {
    if let Some(why) = &state.refusal {
        kit::refusal_wrapped(ui, why);
    }
    let settings = match &state.settings {
        Ok(settings) => Some(settings.clone()),
        Err(why) => {
            kit::refusal_wrapped(ui, why);
            kit::hint(
                ui,
                "Fix or remove that file to change these limits",
                "Nothing is saved over a file that can't be read.",
            );
            None
        }
    };
    if state.workflows.is_empty() {
        kit::note(ui, "No workflow is installed.");
    }
    let mut next = settings.clone();
    for (n, listed) in state.workflows.iter().enumerate() {
        // A rule between workflows, so each one's fields read as its own.
        if n > 0 {
            kit::rule(ui);
        }
        ui.push_id(("plugin", listed.id.as_str()), |ui| {
            let (_full_title, status, notes) = row(listed);
            let t = sparksmith_ui::theme::Tokens::get();
            let (name, version) = match &listed.loaded {
                Some(l) => (l.workflow.title.as_str(), Some(l.workflow.version.as_str())),
                None => (listed.id.as_str(), None),
            };
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = t.space_8;
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    name,
                    0.0,
                    egui::TextFormat {
                        font_id: sparksmith_ui::ui_kit::type_face::semibold(t.font_label),
                        color: t.form_ink,
                        ..Default::default()
                    },
                );
                if let Some(ver) = version {
                    job.append(
                        &format!(" v{ver}"),
                        0.0,
                        egui::TextFormat {
                            font_id: egui::FontId::proportional(t.font_small),
                            color: t.form_dim,
                            background: t.panel_header,
                            ..Default::default()
                        },
                    );
                }
                ui.add(egui::Label::new(job).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        egui::RichText::new(&status)
                            .size(t.font_small)
                            .color(t.form_dim),
                    );
                });
            });
            for note in &notes {
                kit::note(ui, note);
            }
            let plugin = listed
                .loaded
                .as_ref()
                .is_some_and(|l| l.workflow.module.is_some());
            if let Some(next) = next.as_mut().filter(|_| plugin && listed.available()) {
                let mut limits = next.plugin_limits(&listed.id);
                limit_rows(ui, &mut limits);
                if limits == PluginLimits::default() {
                    next.plugins.remove(&listed.id);
                } else {
                    next.plugins.insert(listed.id.clone(), limits);
                }
            }
        });
    }
    kit::hint(
        ui,
        "A plugin's run stops, naming the limit, at the first of these it reaches",
        &format!(
            "Steps: {} to {}. Content: the replies, answers and files a run keeps, {} to {} MiB. \
             These are yours: a plugin cannot set or raise them. Workflows are files in the \
             library or in <config>/assist/workflows/<id>/; yours takes the place of a shipped \
             one of the same id only when its version is newer.",
            PLUGIN_STEPS_RANGE.0,
            PLUGIN_STEPS_RANGE.1,
            PLUGIN_CONTENT_MIB_RANGE.0,
            PLUGIN_CONTENT_MIB_RANGE.1
        ),
    );
    if let Some(next) = next
        && settings.as_ref() != Some(&next)
    {
        state.commit(next);
    }
}

/// The step and content limits of one plugin, each refused in words when
/// out of range ([`kit::number_row`]).
pub(super) fn limit_rows(ui: &mut egui::Ui, limits: &mut PluginLimits) {
    number_u64(ui, "Steps", &mut limits.steps, "", PLUGIN_STEPS_RANGE);
    number_u64(
        ui,
        "Content kept",
        &mut limits.content_mib,
        "MiB",
        PLUGIN_CONTENT_MIB_RANGE,
    );
}

/// A workflow's title with its version; a short status: where it comes
/// from and whether it can run here; and the notes said in full under it:
/// the folder of a copy of the person's, why one cannot run, and a copy of
/// theirs that is not used.
pub(super) fn row(listed: &Listed) -> (String, String, Vec<String>) {
    let source = match (listed.source, &listed.replaces) {
        (Source::Shipped, _) => "Shipped".to_owned(),
        (Source::User, Some(shipped)) => format!("Yours, in place of the shipped {shipped}"),
        (Source::User, None) => "Yours".to_owned(),
    };
    let title = match &listed.loaded {
        Some(l) => format!("{} v{}", l.workflow.title, l.workflow.version),
        None => listed.id.clone(),
    };
    let status = if listed.available() {
        format!("{source} · available")
    } else {
        format!("{source} · unavailable")
    };
    let mut notes = Vec::new();
    if listed.source == Source::User {
        notes.push(format!("From {}", listed.folder.display()));
    }
    notes.extend(listed.why_not.iter().cloned());
    // A copy of the person's that is not used is named beside the shipped one.
    notes.extend(listed.unused.iter().cloned());
    (title, status, notes)
}
