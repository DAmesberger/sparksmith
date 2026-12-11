//! Compact modal for submitting registered-user part issues to
//! `POST /v1/entries/{publisher}/{name}/issues`.
//!
//! Offline / signed-out invariant:
//! - Submitting requires a signed-in Sparksmith Hub session; signed-out users
//!   see a clear prompt directing them to sign in on `hub.sparksmith.io`.
use crate::kit;
use sparksmith_assist::hub_review::{
    CreatePartIssueRequest, EntryId, PartIssueCategory, PartIssueSummary, submit_part_issue,
};
use sparksmith_assist::model::keys;
use sparksmith_hub_contract::limits::{MAX_PART_ISSUE_DESCRIPTION, MAX_PART_ISSUE_TITLE};
use sparksmith_ui::ui_kit::{self, Button};
use std::sync::mpsc::{self, Receiver};

/// Modal state for reporting an issue against an online Hub part.
#[derive(Default)]
pub struct PartIssueModal {
    pub open: bool,
    pub entry_id: String,
    pub part_label: String,
    pub category: Option<PartIssueCategory>,
    pub title: String,
    pub description: String,
    pub submitting: bool,
    pub error: Option<String>,
    pub submitted: Option<PartIssueSummary>,
    pending: Option<Receiver<Result<PartIssueSummary, String>>>,
}

impl PartIssueModal {
    /// Open the modal pre-filled for an online Hub entry.
    pub fn open_for(&mut self, entry_id: String, part_label: String) {
        self.open = true;
        self.entry_id = entry_id;
        self.part_label = part_label;
        self.category = Some(PartIssueCategory::PinoutError);
        self.title.clear();
        self.description.clear();
        self.submitting = false;
        self.error = None;
        self.submitted = None;
        self.pending = None;
    }

    fn selected_category(&self) -> PartIssueCategory {
        self.category.unwrap_or(PartIssueCategory::PinoutError)
    }

    /// Poll background submission and draw the modal when open.
    pub fn show(&mut self, ctx: &egui::Context, signed_in: bool, registry_url: &str) {
        if let Some(rx) = &self.pending
            && let Ok(result) = rx.try_recv()
        {
            self.pending = None;
            self.submitting = false;
            match result {
                Ok(summary) => {
                    self.error = None;
                    self.submitted = Some(summary);
                }
                Err(why) => {
                    self.error = Some(why);
                }
            }
        }
        if !self.open {
            return;
        }
        let mut keep_open = self.open;
        let mut start_submit = false;
        egui::Window::new("Report part issue")
            .id(egui::Id::unique("part-issue-report-modal"))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(420.0, 0.0))
            .open(&mut keep_open)
            .show(ctx, |ui| {
                ui.label(egui::RichText::new(&self.part_label).strong());
                ui.label(egui::RichText::new(&self.entry_id).small().weak());
                ui.add_space(6.0);

                if !signed_in {
                    kit::status(
                        ui,
                        "Sign in on hub.sparksmith.io to report a part issue.",
                        kit::Tone::Warning,
                    );
                    ui.add_space(4.0);
                    ui.hyperlink_to(
                        "Open hub.sparksmith.io",
                        "https://hub.sparksmith.io/account",
                    );
                    ui.add_space(8.0);
                    kit::actions(ui, |ui| {
                        if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                            self.open = false;
                        }
                    });
                    return;
                }

                if let Some(summary) = &self.submitted {
                    kit::status(
                        ui,
                        &format!("Issue {} submitted. Thank you for reporting.", summary.id),
                        kit::Tone::Note,
                    );
                    ui.add_space(8.0);
                    kit::actions(ui, |ui| {
                        if kit::primary(ui, "Done", true).clicked() {
                            self.open = false;
                        }
                    });
                    return;
                }

                let mut cat = self.selected_category();
                let options: Vec<(PartIssueCategory, String)> = PartIssueCategory::ALL
                    .iter()
                    .map(|&c| (c, c.display_label().to_owned()))
                    .collect();
                kit::row(ui, "Category", |ui| {
                    kit::dropdown(ui, "part-issue-category", &mut cat, &options);
                });
                self.category = Some(cat);

                kit::row(ui, "Title", |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.title)
                            .hint_text("Short summary (e.g. Pin 3 and 4 swapped)")
                            .char_limit(MAX_PART_ISSUE_TITLE)
                            .desired_width(ui.available_width()),
                    );
                });
                ui.add_space(4.0);
                ui.label(egui::RichText::new("Description").small().weak());
                ui.add(
                    egui::TextEdit::multiline(&mut self.description)
                        .hint_text("Datasheet section, table, or measured discrepancy…")
                        .desired_rows(5)
                        .char_limit(MAX_PART_ISSUE_DESCRIPTION)
                        .desired_width(ui.available_width()),
                );

                if let Some(why) = &self.error {
                    ui.add_space(4.0);
                    kit::refusal_wrapped(ui, why);
                }

                ui.add_space(8.0);
                let ready = !self.submitting
                    && !self.title.trim().is_empty()
                    && !self.description.trim().is_empty();
                kit::actions(ui, |ui| {
                    let label = if self.submitting {
                        "Submitting…"
                    } else {
                        "Submit issue"
                    };
                    if kit::primary(ui, label, ready).clicked() {
                        start_submit = true;
                    }
                    if ui_kit::button(ui, "Cancel", Button::Normal).clicked() {
                        self.open = false;
                    }
                });
            });
        self.open = self.open && keep_open;

        if start_submit {
            let Some(entry_id) = EntryId::parse(&self.entry_id) else {
                self.error = Some(format!(
                    "Cannot report issue: '{}' is not a valid Hub entry id (publisher/name).",
                    self.entry_id
                ));
                return;
            };
            let request = CreatePartIssueRequest {
                category: self.selected_category(),
                title: self.title.trim().to_owned(),
                description: self.description.trim().to_owned(),
                revision: None,
            };
            if let Err(err) = request.check() {
                self.error = Some(err.to_string());
                return;
            }
            self.submitting = true;
            self.error = None;
            let url = registry_url.to_owned();
            let ctx_clone = ctx.clone();
            let (tx, rx) = mpsc::channel();
            self.pending = Some(rx);
            std::thread::spawn(move || {
                let token = keys::account_token_get(&url).ok().flatten();
                let res = submit_part_issue(&url, token, &entry_id, &request);
                let _ = tx.send(res);
                ctx_clone.request_repaint();
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_out_modal_prompts_hub_sign_in() {
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut modal = PartIssueModal::default();
        modal.open_for("sparksmith/ap63203".into(), "AP63203".into());
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        };
        let _ = crate::test_frame::run(&ctx, input(), |_ui| {
            modal.show(&ctx, false, "https://hub.sparksmith.io");
        });
        let output = crate::test_frame::run(&ctx, input(), |_ui| {
            modal.show(&ctx, false, "https://hub.sparksmith.io");
        });
        let mut texts = Vec::new();
        fn walk(s: &egui::Shape, out: &mut Vec<String>) {
            match s {
                egui::Shape::Text(t) => out.push(t.galley.job.text.clone()),
                egui::Shape::Vec(v) => v.iter().for_each(|c| walk(c, out)),
                _ => {}
            }
        }
        for s in &output.shapes {
            walk(&s.shape, &mut texts);
        }
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Sign in on hub.sparksmith.io to report a part issue.")),
            "{texts:?}"
        );
    }
}
