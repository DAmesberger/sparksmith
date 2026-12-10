//! Publish Part to Hub Registry modal (`part.publish-hub`, and the
//! `Publish to Hub…` button in the Part Editor identity bar).
//!
//! Inspects the open component/part's published project revision, closure,
//! publish findings, and 3D-model gate status, shows the signed-in Hub handle
//! (or prompts to sign in), and runs `library.publish_to_registry` off-thread
//! so the UI never blocks.
use super::App;
use crate::kit::{self, severity::Level, toast};
use sparksmith_automation::session::online::OnlineSource;
use sparksmith_automation::session::online_publish::{
    DEFAULT_LICENCE, RegistryPublishParams, confirmation,
};
use sparksmith_core::diagnostics::Stage;
use sparksmith_core::format::EditorFile;
use sparksmith_core::ids::{DefinitionId, DefinitionKind, DefinitionRef};
use sparksmith_core::library::bundle;
use sparksmith_core::library::package_model::PackageModel;
use sparksmith_core::library::{Definition, Library, publish_findings};
use sparksmith_core::{Engine, Project};
use sparksmith_hub_contract::publish::{EntryName, EntryVersion, PublisherSlug, Spdx, Visibility};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// 3D-model gate status for a part closure about to be published to Hub.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelGateStatus {
    Ready(String),
    EnvelopeOnly,
    NoBody,
    NoPackage,
}

impl ModelGateStatus {
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Ready(kind) => format!("Passed · {kind} 3D model attached"),
            Self::EnvelopeOnly => {
                "Advisory · envelope box only (attach a STEP or Solidcraft 3D model)".into()
            }
            Self::NoBody => "Passed · no 3D body (copper/marking only)".into(),
            Self::NoPackage => "No package in closure".into(),
        }
    }
}

/// Resolved target metadata and gate evaluation for the Publish to Hub modal.
#[derive(Clone, Debug)]
pub(crate) struct PublishTargetInfo {
    /// Published project revision to upload (`None` if the component is still only a draft).
    pub root: Option<DefinitionRef>,
    /// Human-readable display name.
    pub display_name: String,
    /// Suggested entry slug (folded MPN or component name).
    pub suggested_slug: String,
    /// Revision chip (`"r3"` or `"Unpublished draft"`).
    pub revision_label: String,
    /// 3D-model gate summary across all packages in the closure.
    pub model_gate: ModelGateStatus,
    /// Blocking publish findings (must be empty to upload).
    pub blocking_findings: Vec<String>,
    /// Advisory publish findings (informational).
    pub advisory_count: usize,
}

/// Fold a part name or MPN into a valid Hub entry slug candidate (`[a-z0-9-]`).
pub(crate) fn suggest_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !out.is_empty() && !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.len() >= 2 {
        trimmed.chars().take(64).collect()
    } else {
        "custom-part".into()
    }
}

/// Evaluate the 3D-model gate across all packages in `members`.
fn evaluate_model_gate(library: &Library, members: &[DefinitionRef]) -> ModelGateStatus {
    let mut saw_package = false;
    let mut saw_envelope = false;
    let mut saw_no_body = false;
    for member in members {
        if let Some((_, Definition::Package(pkg))) = library.definition(*member) {
            saw_package = true;
            match &pkg.model {
                PackageModel::Library(_) => return ModelGateStatus::Ready("STEP / library".into()),
                PackageModel::PartFile(_) => {
                    return ModelGateStatus::Ready("Solidcraft parametric".into());
                }
                PackageModel::Envelope { .. } => saw_envelope = true,
                PackageModel::NoBody => saw_no_body = true,
            }
        }
    }
    if !saw_package {
        ModelGateStatus::NoPackage
    } else if saw_envelope {
        ModelGateStatus::EnvelopeOnly
    } else if saw_no_body {
        ModelGateStatus::NoBody
    } else {
        ModelGateStatus::NoPackage
    }
}

/// Inspect `engine` to resolve the target component/part for Publish to Hub.
pub(crate) fn resolve_target(
    engine: &Engine,
    preferred: Option<DefinitionId>,
) -> Option<PublishTargetInfo> {
    let project: &Project = engine.project();
    let library = &project.library;

    // 1. Prefer a published revision matching `preferred` (or its Part if one exists).
    let published_component = preferred
        .and_then(|id| library.latest_components().into_iter().find(|c| c.id == id))
        .or_else(|| library.latest_components().into_iter().next());

    if let Some(comp) = published_component {
        // If there is a published manufacturer Part for this component, publish the Part root
        // (its closure includes the component, symbol, package, and footprint); otherwise
        // publish the Component root directly.
        let matching_part = library
            .latest_parts()
            .into_iter()
            .find(|p| p.definition.component.id == comp.id);
        let (root, display_name, slug_source, rev) = if let Some(part) = matching_part {
            let root = DefinitionRef {
                kind: DefinitionKind::Part,
                id: part.id,
                revision: part.revision,
            };
            let title = if !part.definition.mpn.trim().is_empty() {
                format!("{} ({})", part.definition.mpn, comp.meta.name)
            } else {
                part.meta.name.clone()
            };
            let slug_src = if !part.definition.mpn.trim().is_empty() {
                part.definition.mpn.as_str()
            } else {
                comp.meta.name.as_str()
            };
            (root, title, slug_src.to_owned(), part.revision)
        } else {
            let root = DefinitionRef {
                kind: DefinitionKind::Component,
                id: comp.id,
                revision: comp.revision,
            };
            (
                root,
                comp.meta.name.clone(),
                comp.meta.name.clone(),
                comp.revision,
            )
        };

        let members = bundle::closure(library, root).unwrap_or_else(|_| vec![root]);
        let mut blocking_findings = Vec::new();
        let mut advisory_count = 0usize;
        for member in &members {
            for finding in publish_findings(library, *member) {
                if finding.blocks_stage(Stage::Publish) {
                    blocking_findings.push(format!(
                        "{}: {}",
                        library.describe(*member),
                        finding.message
                    ));
                } else {
                    advisory_count += 1;
                }
            }
        }
        let model_gate = evaluate_model_gate(library, &members);
        return Some(PublishTargetInfo {
            root: Some(root),
            display_name,
            suggested_slug: suggest_slug(&slug_source),
            revision_label: format!("Published r{}", rev.0),
            model_gate,
            blocking_findings,
            advisory_count,
        });
    }

    // 2. Fallback: an unpublished draft component in the project.
    let draft = preferred
        .and_then(|id| engine.drafts().get(id))
        .or_else(|| {
            engine
                .drafts()
                .items
                .iter()
                .find(|d| d.definition.kind() == DefinitionKind::Component)
        })?;
    Some(PublishTargetInfo {
        root: None,
        display_name: draft.meta.name.clone(),
        suggested_slug: suggest_slug(&draft.meta.name),
        revision_label: "Unpublished draft".into(),
        model_gate: ModelGateStatus::NoPackage,
        blocking_findings: vec![
            "Publish this component to the project library first (Component › Publish) before uploading to Sparksmith Hub.".into(),
        ],
        advisory_count: 0,
    })
}

/// Outcome of the off-thread Hub publish worker.
struct PublishOutcome {
    entry_label: String,
    result: Result<String, String>,
}

/// Persistent state of the Publish Part to Hub modal.
pub(super) struct HubPartPublishWindow {
    open: bool,
    slug: String,
    version: String,
    licence: String,
    visibility: Visibility,
    publisher_input: String,
    /// Last resolved target key so opening a different component refreshes defaults.
    seeded_for: Option<String>,
    job: Option<Receiver<PublishOutcome>>,
    status: Option<(Level, String)>,
    /// Test-only sign-in override: `Some(None)` = signed out, `Some(Some("@handle"))` = signed in.
    #[cfg(test)]
    pub(crate) signed_in_override: Option<Option<String>>,
}

impl Default for HubPartPublishWindow {
    fn default() -> Self {
        Self {
            open: false,
            slug: String::new(),
            version: "1.0.0".into(),
            licence: DEFAULT_LICENCE.into(),
            visibility: Visibility::Public,
            publisher_input: String::new(),
            seeded_for: None,
            job: None,
            status: None,
            #[cfg(test)]
            signed_in_override: None,
        }
    }
}

impl HubPartPublishWindow {
    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
    }

    pub(crate) fn reset(&mut self) {
        self.open = false;
        self.seeded_for = None;
        self.job = None;
        self.status = None;
    }

    pub(crate) fn open(&mut self, target: Option<&PublishTargetInfo>) {
        self.open = true;
        self.status = None;
        if let Some(info) = target {
            let key = format!("{}:{}", info.display_name, info.revision_label);
            if self.seeded_for.as_deref() != Some(key.as_str()) {
                self.slug = info.suggested_slug.clone();
                if self.version.trim().is_empty() {
                    self.version = "1.0.0".into();
                }
                if self.licence.trim().is_empty() {
                    self.licence = DEFAULT_LICENCE.into();
                }
                self.seeded_for = Some(key);
            }
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.job else {
            return;
        };
        match rx.try_recv() {
            Ok(outcome) => {
                self.job = None;
                match outcome.result {
                    Ok(digest) => {
                        let short = digest.get(..12).unwrap_or(&digest);
                        let msg = format!(
                            "Published {} to Sparksmith Hub (digest {short}…)",
                            outcome.entry_label
                        );
                        self.status = Some((Level::Ok, msg.clone()));
                        toast::post(ctx, Level::Ok, msg, Vec::new());
                    }
                    Err(err) => {
                        self.status = Some((Level::Error, err));
                    }
                }
            }
            Err(TryRecvError::Disconnected) => {
                self.job = None;
                self.status = Some((
                    Level::Error,
                    "The Hub publish task stopped unexpectedly".into(),
                ));
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
            }
        }
    }

    fn start_publish(
        &mut self,
        ctx: &egui::Context,
        document: sparksmith_core::Document,
        online: Arc<dyn OnlineSource>,
        params: RegistryPublishParams,
    ) {
        if self.job.is_some() {
            return;
        }
        let entry_label = format!("{}@{}", params.name, params.version);
        let (tx, rx) = mpsc::channel();
        let wake = ctx.clone();
        self.job = Some(rx);
        self.status = None;
        let spawned = std::thread::Builder::new()
            .name("sparksmith-hub-part-publish".into())
            .spawn(sparksmith_core::library::standards::carried(move || {
                let result = (|| -> Result<String, String> {
                    let dk = document.project.stackup.dk_estimates.0.clone();
                    let engine = Engine::from_file_with(EditorFile::from_document(&document), &dk)
                        .map_err(|e| crate::refusal::shown_error(&e))?;
                    let mut params = params;
                    params.expected_revision = engine.revision();
                    let mut session = sparksmith_automation::Session::new(engine);
                    session.set_online(Some(online));
                    let reply = session
                        .execute(sparksmith_automation::Request::PublishToRegistry(params))
                        .map_err(|e| e.to_string())?;
                    let digest = reply
                        .get("digest")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("ok")
                        .to_owned();
                    Ok(digest)
                })();
                let _ = tx.send(PublishOutcome {
                    entry_label,
                    result,
                });
                wake.request_repaint();
            }));
        if let Err(err) = spawned {
            self.job = None;
            self.status = Some((
                Level::Error,
                format!("Could not start Hub publish task: {err}"),
            ));
        }
    }
}

impl App {
    /// Open the Publish Part to Hub modal (`part.publish-hub`).
    pub(super) fn open_hub_part_publish(&mut self) {
        let target = resolve_target(&self.engine, self.part.active_project_component());
        self.hub_part_publish.open(target.as_ref());
    }

    /// Resolve the current signed-in Hub handle (`@publisher` or account label),
    /// respecting the test override when set.
    fn hub_publish_signed_in_handle(&self) -> Option<String> {
        #[cfg(test)]
        if let Some(ref ov) = self.hub_part_publish.signed_in_override {
            return ov.clone();
        }
        self.sources.online().and_then(|o| o.signed_in_handle())
    }

    /// Draw the Publish Part to Hub modal while open.
    pub(super) fn hub_part_publish_window(&mut self, ctx: &egui::Context) {
        self.hub_part_publish.poll(ctx);
        if !self.hub_part_publish.is_open() {
            return;
        }
        let target = resolve_target(&self.engine, self.part.active_project_component());
        let signed_in_handle = self.hub_publish_signed_in_handle();
        let registry_name = self
            .sources
            .online()
            .map(|o| o.client().name())
            .unwrap_or_else(|| "Sparksmith Hub".into());
        let fixed_publisher: Option<String> = self
            .sources
            .online()
            .and_then(|o| match o.client().known() {
                Some(sparksmith_assist::registry::account::Known::SignedIn(Some(account))) => {
                    account.publisher.map(|p| p.slug.to_string())
                }
                _ => None,
            })
            .or_else(|| {
                signed_in_handle
                    .as_deref()
                    .and_then(|h| h.strip_prefix('@'))
                    .map(str::to_owned)
            });

        let mut close_clicked = false;
        let mut sign_in_clicked = false;
        let mut publish_params: Option<RegistryPublishParams> = None;

        let closed = ui_kit::Window::new(
            egui::Id::unique("part-publish-hub"),
            "export",
            "Publish Part to Hub",
        )
        .cards(1.8)
        .show_body(ctx, |ui| {
            kit::form(ui, |ui| {
                // 1. Account / sign-in status
                if let Some(handle) = &signed_in_handle {
                    kit::value_row(ui, "Account", &format!("Signed in as {handle}"));
                    if let Some(slug) = &fixed_publisher {
                        kit::value_row(ui, "Publisher", slug);
                    } else if !handle.starts_with('@') {
                        kit::text_row(
                            ui,
                            "Publisher",
                            &mut self.hub_part_publish.publisher_input,
                        );
                    }
                } else {
                    kit::value_row(ui, "Account", "Not signed in");
                    kit::note(
                        ui,
                        "Sign in to Sparksmith Hub in Settings › Libraries to publish parts to the registry.",
                    );
                    if ui_kit::button(ui, "Sign in…", Button::Normal).clicked() {
                        sign_in_clicked = true;
                    }
                }

                kit::rule(ui);

                // 2. Target part & gate status
                let Some(info) = &target else {
                    kit::note(
                        ui,
                        "No component is open or published in this project yet. Open or create a component in the Component workspace first.",
                    );
                    kit::actions(ui, |ui| {
                        let _ = kit::primary(ui, "Publish", false);
                        if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                            close_clicked = true;
                        }
                    });
                    return;
                };

                kit::value_row(ui, "Part", &info.display_name);
                kit::value_row(ui, "Revision", &info.revision_label);
                kit::value_row(ui, "3D model gate", &info.model_gate.label());

                if info.blocking_findings.is_empty() {
                    let check_summary = if info.advisory_count == 0 {
                        "Passed · ready to publish".to_owned()
                    } else {
                        format!(
                            "Passed · {} advisory {}",
                            info.advisory_count,
                            if info.advisory_count == 1 {
                                "note"
                            } else {
                                "notes"
                            }
                        )
                    };
                    kit::value_row(ui, "Publish checks", &check_summary);
                } else {
                    kit::value_row(
                        ui,
                        "Publish checks",
                        &format!("{} blocking", info.blocking_findings.len()),
                    );
                    for finding in &info.blocking_findings {
                        kit::refusal_wrapped(ui, finding);
                    }
                }

                kit::rule(ui);

                // 3. Editable publication metadata
                kit::text_row(ui, "Slug", &mut self.hub_part_publish.slug);
                kit::text_row(ui, "Version", &mut self.hub_part_publish.version);
                let visibilities = [
                    (Visibility::Public, "Public (catalog)".to_owned()),
                    (Visibility::Private, "Private (account only)".to_owned()),
                    (Visibility::Link, "Unlisted (link only)".to_owned()),
                ];
                kit::choice_row(
                    ui,
                    "Visibility",
                    &mut self.hub_part_publish.visibility,
                    &visibilities,
                );
                kit::text_row(ui, "Licence (SPDX)", &mut self.hub_part_publish.licence);

                // Validate editable inputs live
                let parsed_name = EntryName::parse(self.hub_part_publish.slug.trim());
                let parsed_version = EntryVersion::parse(self.hub_part_publish.version.trim());
                let parsed_licence = Spdx::parse(self.hub_part_publish.licence.trim());
                let parsed_publisher = if fixed_publisher.is_some()
                    || self.hub_part_publish.publisher_input.trim().is_empty()
                {
                    Ok(None)
                } else {
                    PublisherSlug::parse(self.hub_part_publish.publisher_input.trim())
                        .map(Some)
                        .ok_or("Publisher slug must be 2–39 lowercase letters, digits, or '-'.")
                };

                let mut field_err: Option<&str> = None;
                if parsed_name.is_none() {
                    field_err =
                        Some("Slug must be 2–64 lowercase letters, digits, or hyphens (e.g. tlv75733pdbvr).");
                } else if parsed_version.is_none() {
                    field_err = Some("Version must be semantic major.minor.patch (e.g. 1.0.0).");
                } else if parsed_licence.is_none() {
                    field_err = Some(
                        "Licence must be a valid SPDX identifier (e.g. CC0-1.0, MIT, Apache-2.0).",
                    );
                } else if let Err(msg) = parsed_publisher {
                    field_err = Some(msg);
                }
                if let Some(err) = field_err {
                    kit::refusal_wrapped(ui, err);
                }

                let candidate_params = match (
                    info.root,
                    parsed_name,
                    parsed_version,
                    parsed_licence,
                    parsed_publisher,
                ) {
                    (Some(root), Some(name), Some(version), Some(licence), Ok(publisher)) => {
                        Some(RegistryPublishParams {
                            expected_revision: self.engine.revision(),
                            root,
                            name,
                            version,
                            visibility: self.hub_part_publish.visibility,
                            title: Some(info.display_name.clone()),
                            summary: None,
                            licence: Some(licence),
                            publisher,
                            fresh: None,
                        })
                    }
                    _ => None,
                };

                if let Some(ref params) = candidate_params {
                    kit::note(ui, &confirmation(params, &registry_name));
                }

                let busy = self.hub_part_publish.job.is_some();
                if busy {
                    ui.horizontal(|ui| {
                        ui.add(egui::Spinner::new().size(Tokens::get().font_small));
                        kit::note(ui, "Publishing to Sparksmith Hub…");
                    });
                } else if let Some((level, msg)) = &self.hub_part_publish.status {
                    match level {
                        Level::Error => {
                            kit::refusal_wrapped(ui, msg);
                        }
                        _ => {
                            kit::note(ui, msg);
                        }
                    }
                }

                let can_publish = signed_in_handle.is_some()
                    && info.blocking_findings.is_empty()
                    && candidate_params.is_some()
                    && !busy;

                kit::actions(ui, |ui| {
                    if kit::primary(ui, "Publish", can_publish).clicked() {
                        publish_params = candidate_params;
                    }
                    if ui_kit::button(ui, "Close", Button::Normal).clicked() {
                        close_clicked = true;
                    }
                });
            });
        });

        if sign_in_clicked {
            self.hub_part_publish.close();
            if !self.settings_window.is_open() {
                self.settings_window.toggle();
            }
            return;
        }
        if let Some(params) = publish_params {
            if let Some(online) = self.sources.online() {
                let source: Arc<dyn OnlineSource> = online.client();
                let document = self.engine.document().clone();
                self.hub_part_publish
                    .start_publish(ctx, document, source, params);
            } else {
                self.hub_part_publish.status = Some((
                    Level::Error,
                    "Online parts registry is turned off. Enable it in Settings › Libraries first."
                        .into(),
                ));
            }
        }
        if closed || close_clicked {
            self.hub_part_publish.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::ax_harness::{Ax, Fallible};
    use crate::shell::Workspace;
    use egui::{Key, Role};

    #[test]
    fn publish_part_hub_modal_renders_signed_out_and_signed_in_and_closes_on_escape() -> Fallible {
        let mut ax = Ax::new(Workspace::Part)?;
        ax.app.part.open_first(&ax.app.engine);
        ax.settle();

        // Part Editor identity bar includes the "Publish to Hub…" button.
        ax.find(Role::Button, "Publish to Hub…")?;

        // 1. Signed out state.
        ax.app.hub_part_publish.signed_in_override = Some(None);
        ax.app.open_hub_part_publish();
        ax.settle();
        assert!(ax.app.hub_part_publish.is_open());
        assert!(
            ax.texts.iter().any(|t| t.contains("Not signed in")),
            "signed-out status missing: {:?}",
            ax.texts
        );
        ax.find(Role::Button, "Sign in…")?;
        assert!(
            !ax.all(Role::Button, "Publish").is_empty(),
            "Publish button missing"
        );

        // 2. Signed in state.
        ax.app.hub_part_publish.signed_in_override = Some(Some("@alice".into()));
        ax.settle();
        assert!(
            ax.texts.iter().any(|t| t.contains("Signed in as @alice")),
            "signed-in handle missing: {:?}",
            ax.texts
        );
        assert!(
            ax.texts.iter().any(|t| t.contains("3D model gate")),
            "3D model gate label missing: {:?}",
            ax.texts
        );
        assert!(
            !ax.all(Role::Button, "Publish").is_empty(),
            "Publish button missing"
        );
        assert!(
            !ax.all(Role::Button, "Close").is_empty(),
            "Close button missing"
        );

        // 3. Escape closes the modal cleanly via system_windows.
        ax.key(Key::Escape);
        ax.settle();
        assert!(
            !ax.app.hub_part_publish.is_open(),
            "Escape must close Publish Part to Hub modal"
        );
        Ok(())
    }

    #[test]
    fn suggest_slug_folds_mpns_into_valid_entry_names() {
        assert_eq!(suggest_slug("TLV75733PDBVR"), "tlv75733pdbvr");
        assert_eq!(suggest_slug("ESP32-S3 WROOM 1"), "esp32-s3-wroom-1");
        assert_eq!(suggest_slug("!"), "custom-part");
        assert!(EntryName::parse(&suggest_slug("TLV75733PDBVR")).is_some());
    }
}
