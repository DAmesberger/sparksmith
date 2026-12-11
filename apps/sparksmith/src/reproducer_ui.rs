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
                egui::Frame::group(ui.style())
                    .fill(ui.visuals().extreme_bg_color)
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("repro-json-scroll")
                            .min_scrolled_height(180.0)
                            .max_height(240.0)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&bundle.json_preview).monospace(),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Wrap)
                                    .selectable(true),
                                );
                            });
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

    /// GUI-11: The inspectable JSON preview must render as a multi-line
    /// scrollable box instead of collapsing to a single truncated `{...` line.
    #[test]
    fn gui11_reproducer_json_preview_renders_multiline_scrollable_box()
    -> Result<(), Box<dyn std::error::Error>> {
        fn collect(shape: &egui::Shape, out: &mut Vec<(String, usize, f32)>) {
            match shape {
                egui::Shape::Text(t) => out.push((
                    t.galley.job.text.clone(),
                    t.galley.rows.len(),
                    t.galley.rect.height(),
                )),
                egui::Shape::Vec(v) => v.iter().for_each(|s| collect(s, out)),
                _ => {}
            }
        }
        let engine = Engine::demo()?;
        let bundle = build_anonymized_reproducer(engine.project(), None, None)?;
        let mut state = ReproducerModalState {
            open: true,
            bundle: Some(bundle),
            privacy_mode: AiPrivacyMode::EuHybrid,
            locked_sovereign: false,
            signed_in: true,
            busy: false,
            status: None,
            error: None,
        };
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 900.0));
        let mut out = egui::FullOutput::default();
        for _ in 0..3 {
            out = crate::test_frame::run(
                &ctx,
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    let _ = reproducer_window_ui(ui.ctx(), &mut state);
                },
            );
        }
        let mut texts = Vec::new();
        for shape in &out.shapes {
            collect(&shape.shape, &mut texts);
        }
        let json_galley = texts
            .iter()
            .find(|(text, _, _)| text.contains("\"schema_version\"") || text.contains('\n'))
            .ok_or("JSON preview galley not painted")?;
        assert!(
            json_galley.1 > 5 && json_galley.2 > 80.0,
            "JSON preview collapsed instead of rendering multi-line box: rows={}, height={}",
            json_galley.1,
            json_galley.2
        );
        Ok(())
    }
}
