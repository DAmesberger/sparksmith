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
    for listed in &state.workflows {
        ui.push_id(("plugin", listed.id.as_str()), |ui| {
            let (title, status) = row(listed);
            kit::value_row(ui, &title, &status);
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

/// A workflow's title with its version, and where it comes from (a copy of
/// the person's with its folder) and whether it can run here, or why not.
pub(super) fn row(listed: &Listed) -> (String, String) {
    let place = listed.folder.display();
    let source = match (listed.source, &listed.replaces) {
        (Source::Shipped, _) => "Shipped".to_owned(),
        (Source::User, Some(shipped)) => {
            format!("Yours, from {place}, in place of the shipped {shipped}")
        }
        (Source::User, None) => format!("Yours, from {place}"),
    };
    let title = match &listed.loaded {
        Some(l) => format!("{} v{}", l.workflow.title, l.workflow.version),
        None => listed.id.clone(),
    };
    let mut status = if listed.available() {
        format!("{source} · available")
    } else {
        format!("{source} · unavailable: {}", listed.why_not.join("; "))
    };
    // A copy of the person's that is not used is named beside the shipped one.
    if let Some(unused) = &listed.unused {
        status.push_str(" · ");
        status.push_str(unused);
    }
    (title, status)
}
