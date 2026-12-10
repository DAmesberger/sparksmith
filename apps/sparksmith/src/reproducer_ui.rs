//! Opt-in "Report Stuck Route (Anonymized Geometry)" desktop preview & upload
//! modal (`POST /v1/telemetry/sparkroute-reproducer`, contract 1.9).
//!
//! Strictly blocked whenever `eu-sovereign` privacy mode or Hub NDA lock
//! (`locked_sovereign`) is active, and always displays the anonymized summary
//! and inspectable JSON payload before the user clicks **Send anonymized report**.
use crate::kit;
use sparksmith_assist::hub_review::AiPrivacyMode;
use sparksmith_assist::reproducer::{AnonymizedReproBundle, check_reproducer_upload_allowed};
use sparksmith_ui::ui_kit::{self, Button};

/// Actions emitted by the Stuck-Route Reproducer modal to [`crate::app::App`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReproducerModalAction {
    SendReport,
    CopyJson,
    Regenerate,
}

/// Persistent state for the opt-in Stuck-Route Reproducer modal.
#[derive(Default)]
pub struct ReproducerModalState {
    pub open: bool,
    pub bundle: Option<AnonymizedReproBundle>,
    pub privacy_mode: AiPrivacyMode,
    pub locked_sovereign: bool,
    pub signed_in: bool,
    pub busy: bool,
    pub status: Option<String>,
    pub error: Option<String>,
}

impl ReproducerModalState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    /// True when EU Sovereign or NDA project lock forbids uploading geometry.
    pub fn blocked_reason(&self) -> Option<String> {
        check_reproducer_upload_allowed(self.privacy_mode, self.locked_sovereign)
            .err()
            .map(|r| r.message)
    }
}

/// Render the opt-in Stuck-Route Reproducer preview & upload modal while open.
pub fn reproducer_window_ui(
    ctx: &egui::Context,
    state: &mut ReproducerModalState,
) -> Option<ReproducerModalAction> {
    if !state.open {
        return None;
    }
    let mut action = None;
    let blocked = state.blocked_reason();

    let closed = ui_kit::Window::new(
        egui::Id::unique("app-stuck-route-repro"),
        "export",
        "Report Stuck Route (Anonymized Geometry)",
    )
    .show_body(ctx, |ui| {
        kit::note(
            ui,
            "Opt-in geometry report for improving SparkRoute. All designators, net names, part values, MPNs, project title, author info, and file paths are stripped locally before preview.",
        );

        if let Some(reason) = &blocked {
            kit::refusal_wrapped(ui, reason);
        }
        if let Some(err) = &state.error {
            kit::refusal_wrapped(ui, err);
        }
        if let Some(ok) = &state.status {
            kit::note(ui, ok);
        }

        let Some(bundle) = &state.bundle else {
            kit::note(ui, "No anonymized geometry snapshot built yet.");
            kit::actions(ui, |ui| {
                if ui_kit::button(ui, "Build preview", Button::Primary).clicked() {
                    action = Some(ReproducerModalAction::Regenerate);
                }
            });
            return;
        };

        let s = &bundle.summary;
        kit::section(ui, "repro-summary", "Anonymized payload summary", true, None, |ui| {
            kit::value_row(ui, "Copper layers", &s.layer_count.to_string());
            kit::value_row(ui, "Pads (integer nm)", &s.pad_count.to_string());
            kit::value_row(ui, "Obstacles (integer nm)", &s.obstacle_count.to_string());
            kit::value_row(ui, "Nets (numeric index)", &s.net_count.to_string());
            kit::value_row(ui, "Open nets", &s.open_net_count.to_string());
            kit::value_row(
                ui,
                "Diagnostic codes",
                &if bundle.payload.diagnostic_codes.is_empty() {
                    "none".to_owned()
                } else {
                    bundle.payload.diagnostic_codes.join(", ")
                },
            );
            kit::value_row(ui, "JSON payload size", &format!("{} bytes", s.json_bytes));
        });

        kit::section(
            ui,
            "repro-json-preview",
            "Inspectable JSON preview (exact bytes sent)",
            true,
            None,
            |ui| {
                egui::ScrollArea::vertical()
                    .max_height(210.0)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(&bundle.json_preview).monospace(),
                            )
                            .selectable(true),
                        );
                    });
            },
        );

        if !state.signed_in && blocked.is_none() {
            kit::note(
                ui,
                "Sign in to Sparksmith Hub under Settings › Libraries to send anonymized reports, or copy the JSON locally.",
            );
        }

        let can_send = blocked.is_none() && state.signed_in && !state.busy;
        kit::actions(ui, |ui| {
            if ui_kit::button(ui, "Copy JSON", Button::Normal).clicked() {
                action = Some(ReproducerModalAction::CopyJson);
            }
            if ui_kit::button(ui, "Refresh preview", Button::Enabled(!state.busy)).clicked() {
                action = Some(ReproducerModalAction::Regenerate);
            }
            let send_btn = ui_kit::button(
                ui,
                if state.busy {
                    "Sending…"
                } else {
                    "Send anonymized report"
                },
                if can_send {
                    Button::Primary
                } else {
                    Button::Enabled(false)
                },
            );
            let send_resp = if let Some(reason) = &blocked {
                send_btn.on_disabled_hover_text(reason)
            } else if !state.signed_in {
                send_btn.on_disabled_hover_text("Sign in to Sparksmith Hub to upload reports")
            } else {
                send_btn
            };
            if send_resp.clicked() && can_send {
                action = Some(ReproducerModalAction::SendReport);
            }
        });
    });

    if closed {
        state.close();
    }
    action
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_assist::reproducer::build_anonymized_reproducer;
    use sparksmith_core::Engine;

    #[test]
    fn reproducer_modal_blocks_when_eu_sovereign_or_nda_locked()
    -> Result<(), Box<dyn std::error::Error>> {
        let engine = Engine::demo()?;
        let bundle = build_anonymized_reproducer(engine.project(), None, None)?;
        let mut state = ReproducerModalState {
            open: true,
            bundle: Some(bundle),
            privacy_mode: AiPrivacyMode::EuSovereign,
            locked_sovereign: false,
            signed_in: true,
            busy: false,
            status: None,
            error: None,
        };
        assert!(state.blocked_reason().is_some());

        state.privacy_mode = AiPrivacyMode::EuHybrid;
        state.locked_sovereign = true;
        assert!(state.blocked_reason().is_some());

        state.locked_sovereign = false;
        assert!(state.blocked_reason().is_none());
        Ok(())
    }
}
