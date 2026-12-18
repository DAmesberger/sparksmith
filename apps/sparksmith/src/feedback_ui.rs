//! Unified in-app feedback & bug reporting modal (`POST /v1/feedback/issues`,
//! contract 1.11).
//!
//! Covers both UI/UX / general desktop issues and AI Assistant turn reports:
//! - Pre-modal framebuffer screenshot with interactive Red Highlight (`#EF4444`)
//!   and irreversible solid Black Privacy Redact (`#000000`) pixel baking.
//! - 12-item safe UI breadcrumb ring buffer (`UiActionTrail`, zero PII/paths).
//! - Live Smart Recommendation Banner for AI Chat turns.
//! - Strict NDA / EU Sovereign lock enforcement (`locked_sovereign`).
//! - Expandable "Inspect payload…" JSON + screenshot preview.
//! - Signed-in ("Send Report") and rate-limited anonymous ("Send Anonymously")
//!   submission, plus always-available offline **Copy Markdown** and
//!   **Save Local `.zip`** fallbacks.
use crate::kit;
use base64::Engine as _;
use image::ImageEncoder as _;
use sparksmith_assist::feedback::{
    AttachmentRecommendations, ChatTurnSignals, recommend_attachments,
};
use sparksmith_assist::hub_review::{
    AiPrivacyMode, CreateFeedbackIssueRequest, FeedbackCategory, FeedbackEntryPoint,
    FeedbackIssueReceipt, submit_feedback_issue,
};
use sparksmith_assist::model::keys;
use sparksmith_assist::reproducer::check_reproducer_upload_allowed;
use sparksmith_hub_contract::limits::{
    MAX_FEEDBACK_ACTIONS, MAX_FEEDBACK_DESCRIPTION, MAX_FEEDBACK_META_SHORT,
    MAX_FEEDBACK_SCREENSHOT_PNG_BYTES, MAX_FEEDBACK_TITLE,
};
use sparksmith_ui::theme::Tokens;
use sparksmith_ui::ui_kit::{self, Button, type_face};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};

const MAX_SCREENSHOT_WIDTH: u32 = 1600;
const HIGHLIGHT_RGBA: [u8; 4] = [0xEF, 0x44, 0x44, 0xFF];
const REDACT_RGBA: [u8; 4] = [0x00, 0x00, 0x00, 0xFF];
const HIGHLIGHT_STROKE_PX: u32 = 3;

/// Sanitize a UI navigation/command breadcrumb token so only static-style
/// ASCII identifiers (`workspace:pcb`, `cmd:app.report_issue`,
/// `modal:open(feedback)`) can enter [`UiActionTrail`] — never file paths,
/// net names, part values, designators, or free-form user text.
pub fn sanitize_action_token(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains('@')
    {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ':' | '(' | ')' | '.' | '-'))
        .take(MAX_FEEDBACK_META_SHORT)
        .collect();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// 12-item bounded ring buffer of safe UI navigation & command tokens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiActionTrail {
    items: VecDeque<String>,
}

impl UiActionTrail {
    /// Record a safe UI action token, silently dropping unsafe/empty tokens
    /// and evicting the oldest entry past [`MAX_FEEDBACK_ACTIONS`] (12).
    pub fn record(&mut self, token: impl AsRef<str>) {
        let Some(clean) = sanitize_action_token(token.as_ref()) else {
            return;
        };
        if self.items.len() >= MAX_FEEDBACK_ACTIONS {
            self.items.pop_front();
        }
        self.items.push_back(clean);
    }

    /// Snapshot the recorded trail in chronological order (at most 12 items).
    pub fn snapshot(&self) -> Vec<String> {
        self.items.iter().cloned().collect()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

/// Active interactive drawing tool on the feedback screenshot canvas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AnnotationTool {
    #[default]
    Highlight,
    Redact,
}

/// One user-drawn annotation box stored in normalized `[0.0..=1.0]` image
/// coordinates so preview display and baked PNG pixels align identically.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ScreenshotAnnotation {
    HighlightRect(egui::Rect),
    RedactRect(egui::Rect),
}

impl ScreenshotAnnotation {
    fn normalized_rect(self) -> egui::Rect {
        match self {
            Self::HighlightRect(r) | Self::RedactRect(r) => clamp_norm_rect(r),
        }
    }
}

fn clamp_norm_pos(p: egui::Pos2) -> egui::Pos2 {
    egui::pos2(p.x.clamp(0.0, 1.0), p.y.clamp(0.0, 1.0))
}

fn clamp_norm_rect(r: egui::Rect) -> egui::Rect {
    egui::Rect::from_two_pos(clamp_norm_pos(r.min), clamp_norm_pos(r.max))
}

/// Captured pre-modal framebuffer screenshot plus interactive Red Highlight
/// and irreversible solid Black Privacy Redact annotations.
pub struct FeedbackScreenshot {
    pub raw: egui::ColorImage,
    pub texture: Option<egui::TextureHandle>,
    pub annotations: Vec<ScreenshotAnnotation>,
    drag_start: Option<egui::Pos2>,
    drag_current: Option<egui::Pos2>,
    version: u64,
    cached_bake: Option<(u64, Vec<u8>, u32, u32)>,
}

impl FeedbackScreenshot {
    pub fn new(raw: egui::ColorImage) -> Self {
        Self {
            raw,
            texture: None,
            annotations: Vec::new(),
            drag_start: None,
            drag_current: None,
            version: 1,
            cached_bake: None,
        }
    }

    pub fn push_annotation(&mut self, ann: ScreenshotAnnotation) {
        self.annotations.push(ann);
        self.version = self.version.saturating_add(1);
    }

    pub fn undo(&mut self) {
        if self.annotations.pop().is_some() {
            self.version = self.version.saturating_add(1);
        }
    }

    pub fn clear(&mut self) {
        if !self.annotations.is_empty() {
            self.annotations.clear();
            self.version = self.version.saturating_add(1);
        }
    }

    fn ensure_texture(&mut self, ctx: &egui::Context) -> &egui::TextureHandle {
        self.texture.get_or_insert_with(|| {
            ctx.load_texture(
                "feedback-screenshot-preview",
                self.raw.clone(),
                egui::TextureOptions::LINEAR,
            )
        })
    }

    /// Downscale smoothly if wider than 1600px, paint 3px red highlight
    /// borders and irreversibly overwrite every [`ScreenshotAnnotation::RedactRect`]
    /// with solid opaque black `(0, 0, 0, 255)`, and encode as PNG bytes.
    #[cfg(test)]
    pub fn bake_annotated_png(&self) -> Result<Vec<u8>, String> {
        let (bytes, _, _) = self.bake_annotated_png_with_dims()?;
        Ok(bytes)
    }

    fn bake_annotated_png_with_dims(&self) -> Result<(Vec<u8>, u32, u32), String> {
        let w = u32::try_from(self.raw.width()).map_err(|e| e.to_string())?;
        let h = u32::try_from(self.raw.height()).map_err(|e| e.to_string())?;
        if w == 0 || h == 0 {
            return Err("captured screenshot is empty".to_owned());
        }
        let mut raw_bytes = Vec::with_capacity(self.raw.pixels.len().saturating_mul(4));
        for px in &self.raw.pixels {
            raw_bytes.extend_from_slice(&px.to_array());
        }
        let base = image::RgbaImage::from_raw(w, h, raw_bytes)
            .ok_or_else(|| format!("invalid screenshot buffer {w}x{h}"))?;

        for max_w in [MAX_SCREENSHOT_WIDTH, 1280, 960, 720] {
            let mut img = if base.width() > max_w {
                let target_h = ((u64::from(base.height()) * u64::from(max_w))
                    / u64::from(base.width()).max(1))
                .max(1);
                let target_h = u32::try_from(target_h).unwrap_or(1);
                image::imageops::resize(
                    &base,
                    max_w,
                    target_h,
                    image::imageops::FilterType::Triangle,
                )
            } else {
                base.clone()
            };
            paint_annotations(&mut img, &self.annotations);
            let mut png = Vec::new();
            let encoder = image::codecs::png::PngEncoder::new(&mut png);
            encoder
                .write_image(
                    img.as_raw(),
                    img.width(),
                    img.height(),
                    image::ExtendedColorType::Rgba8,
                )
                .map_err(|e| format!("failed to encode PNG screenshot: {e}"))?;
            if png.len() <= MAX_FEEDBACK_SCREENSHOT_PNG_BYTES || max_w == 720 {
                return Ok((png, img.width(), img.height()));
            }
        }
        Err("annotated screenshot exceeds maximum size".to_owned())
    }

    /// Return cached baked PNG bytes and final `(width, height)`, rebuilding
    /// only when annotations change.
    pub fn baked_cached(&mut self) -> Result<(&[u8], u32, u32), String> {
        let needs_rebuild = match &self.cached_bake {
            Some((v, _, _, _)) => *v != self.version,
            None => true,
        };
        if needs_rebuild {
            let (bytes, w, h) = self.bake_annotated_png_with_dims()?;
            self.cached_bake = Some((self.version, bytes, w, h));
        }
        match &self.cached_bake {
            Some((_, bytes, w, h)) => Ok((bytes.as_slice(), *w, *h)),
            None => Err("screenshot bake cache unavailable".to_owned()),
        }
    }
}

fn norm_rect_to_pixel_bounds(r: egui::Rect, w: u32, h: u32) -> Option<(u32, u32, u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let wf = w as f32;
    let hf = h as f32;
    let x0 = (r.min.x * wf).floor().clamp(0.0, (w - 1) as f32) as u32;
    let y0 = (r.min.y * hf).floor().clamp(0.0, (h - 1) as f32) as u32;
    let x1 = (r.max.x * wf).ceil().clamp(1.0, wf) as u32;
    let y1 = (r.max.y * hf).ceil().clamp(1.0, hf) as u32;
    if x1 <= x0 || y1 <= y0 {
        return None;
    }
    Some((x0, y0, x1, y1))
}

fn paint_annotations(img: &mut image::RgbaImage, annotations: &[ScreenshotAnnotation]) {
    let (w, h) = img.dimensions();
    // Pass 1: paint 3px red highlight frames.
    for ann in annotations {
        if let ScreenshotAnnotation::HighlightRect(rect) = *ann
            && let Some((x0, y0, x1, y1)) = norm_rect_to_pixel_bounds(clamp_norm_rect(rect), w, h)
        {
            let stroke = HIGHLIGHT_STROKE_PX;
            for y in y0..y1 {
                let top_or_bot = y < y0.saturating_add(stroke) || y >= y1.saturating_sub(stroke);
                for x in x0..x1 {
                    let left_or_right =
                        x < x0.saturating_add(stroke) || x >= x1.saturating_sub(stroke);
                    if top_or_bot || left_or_right {
                        img.put_pixel(x, y, image::Rgba(HIGHLIGHT_RGBA));
                    }
                }
            }
        }
    }
    // Pass 2: destructively paint solid opaque black `(0,0,0,255)` over every
    // redaction rectangle LAST so redacted data is irreversibly gone.
    for ann in annotations {
        if let ScreenshotAnnotation::RedactRect(rect) = *ann
            && let Some((x0, y0, x1, y1)) = norm_rect_to_pixel_bounds(clamp_norm_rect(rect), w, h)
        {
            for y in y0..y1 {
                for x in x0..x1 {
                    img.put_pixel(x, y, image::Rgba(REDACT_RGBA));
                }
            }
        }
    }
}

/// Snapshot passed into [`FeedbackModal::open`] when the user triggers issue
/// reporting from Help, shortcut, Command Palette, status bar, or AI Chat.
#[derive(Clone)]
pub struct FeedbackContext {
    pub entry_point: FeedbackEntryPoint,
    pub default_category: FeedbackCategory,
    pub app_version: String,
    pub git_sha: String,
    pub os: String,
    pub gpu_backend: Option<String>,
    pub workspace: String,
    pub open_panels: Vec<String>,
    pub recent_actions: Vec<String>,
    pub ai_run_id: Option<String>,
    pub ai_privacy_mode: AiPrivacyMode,
    pub locked_sovereign: bool,
    pub chat_signals: Option<ChatTurnSignals>,
    pub chat_log_json: Option<String>,
    pub repro_bundle_json: Option<String>,
    pub screenshot: Option<egui::ColorImage>,
}

/// Desktop modal for submitting unified in-app feedback & bug reports.
#[derive(Default)]
pub struct FeedbackModal {
    pub open: bool,
    pub entry_point: FeedbackEntryPoint,
    pub category: FeedbackCategory,
    pub title: String,
    pub description: String,
    pub app_version: String,
    pub git_sha: String,
    pub os: String,
    pub gpu_backend: Option<String>,
    pub workspace: String,
    pub open_panels: Vec<String>,
    pub recent_actions: Vec<String>,
    pub ai_run_id: Option<String>,
    pub ai_privacy_mode: AiPrivacyMode,
    pub locked_sovereign: bool,
    pub chat_signals: Option<ChatTurnSignals>,
    pub chat_log_json: Option<String>,
    pub repro_bundle_json: Option<String>,
    pub screenshot: Option<FeedbackScreenshot>,
    pub tool: AnnotationTool,
    pub include_screenshot: bool,
    pub include_chat_log: bool,
    pub include_repro: bool,
    pub submitting: bool,
    pub saving_zip: bool,
    pub status_note: Option<String>,
    pub error: Option<String>,
    pub submitted: Option<FeedbackIssueReceipt>,
    pending_submit: Option<Receiver<Result<FeedbackIssueReceipt, String>>>,
    pending_zip: Option<Receiver<Result<Option<String>, String>>>,
    /// Late-arriving window screenshot from `egui::Context::request_screenshot`
    /// (e.g. slow software Vulkan / Lavapipe readback on Xvfb).
    pending_screenshot: Option<Receiver<Arc<egui::ColorImage>>>,
    /// Async image file picker fallback ("Attach image…").
    pending_attach_image: Option<Receiver<Result<Option<egui::ColorImage>, String>>>,
    /// Set when the user clicks "Capture screenshot" to request a fresh window capture.
    recapture_requested: bool,
}

impl FeedbackModal {
    /// Open and initialize the modal from `context`.
    pub fn open(&mut self, context: FeedbackContext) {
        let has_chat = context.chat_log_json.is_some();
        let recs = recommend_attachments(
            context.entry_point,
            context.chat_signals.as_ref(),
            "",
            "",
            has_chat,
            context.ai_privacy_mode,
            context.locked_sovereign,
        );

        self.open = true;
        self.entry_point = context.entry_point;
        self.category = context.default_category;
        self.title.clear();
        self.description.clear();
        self.app_version = truncate_short(&context.app_version, MAX_FEEDBACK_META_SHORT);
        self.git_sha = truncate_short(&context.git_sha, MAX_FEEDBACK_META_SHORT);
        self.os = truncate_short(&context.os, MAX_FEEDBACK_META_SHORT);
        self.gpu_backend = context.gpu_backend.map(|g| truncate_short(&g, 128));
        self.workspace = truncate_short(&context.workspace, MAX_FEEDBACK_META_SHORT);
        self.open_panels = context
            .open_panels
            .into_iter()
            .take(16)
            .map(|p| truncate_short(&p, MAX_FEEDBACK_META_SHORT))
            .collect();
        self.recent_actions = context
            .recent_actions
            .into_iter()
            .filter_map(|t| sanitize_action_token(&t))
            .take(MAX_FEEDBACK_ACTIONS)
            .collect();
        self.ai_run_id = context.ai_run_id.map(|r| truncate_short(&r, 128));
        self.ai_privacy_mode = context.ai_privacy_mode;
        self.locked_sovereign = context.locked_sovereign;
        self.chat_signals = context.chat_signals;
        self.chat_log_json = if context.locked_sovereign {
            None
        } else {
            context.chat_log_json
        };
        self.repro_bundle_json = if context.locked_sovereign {
            None
        } else {
            context.repro_bundle_json
        };
        self.screenshot = if context.locked_sovereign {
            None
        } else {
            context.screenshot.map(FeedbackScreenshot::new)
        };
        self.tool = AnnotationTool::Highlight;
        self.include_screenshot =
            !context.locked_sovereign && recs.auto_check_screenshot && self.screenshot.is_some();
        self.include_chat_log = false;
        self.include_repro = false;
        self.submitting = false;
        self.saving_zip = false;
        self.status_note = None;
        self.error = None;
        self.submitted = None;
        self.pending_submit = None;
        self.pending_zip = None;
        self.pending_screenshot = None;
        self.pending_attach_image = None;
        self.recapture_requested = false;
    }

    /// Attach a still-in-flight screenshot receiver so slow GPU/Lavapipe
    /// readbacks populate the modal live as soon as the frame arrives.
    pub fn attach_pending_screenshot(&mut self, rx: Receiver<Arc<egui::ColorImage>>) {
        if !self.locked_sovereign {
            self.pending_screenshot = Some(rx);
        }
    }

    /// Populate or replace the screenshot directly and enable it for annotation.
    pub fn set_screenshot(&mut self, image: egui::ColorImage) {
        if self.locked_sovereign {
            return;
        }
        self.screenshot = Some(FeedbackScreenshot::new(image));
        self.include_screenshot = true;
        self.pending_screenshot = None;
        self.error = None;
    }

    /// Take a pending "Capture screenshot" request once.
    pub fn take_recapture_request(&mut self) -> bool {
        std::mem::take(&mut self.recapture_requested)
    }

    /// Spawn a background file picker to attach a PNG/JPEG/WebP screenshot.
    fn start_attach_image(&mut self, ctx: &egui::Context) {
        if self.locked_sovereign || self.pending_attach_image.is_some() {
            return;
        }
        let dialog = crate::file_picker::dialog(ctx)
            .set_title("Attach screenshot")
            .add_filter("Images", &["png", "jpg", "jpeg", "webp"]);
        match crate::file_picker::pick_file_then(
            ctx,
            dialog,
            "sparksmith-feedback-image",
            |picked| match picked {
                None => Ok(None),
                Some(path) => image::open(&path)
                    .map(|img| {
                        let rgba = img.to_rgba8();
                        let size = [rgba.width() as usize, rgba.height() as usize];
                        Some(egui::ColorImage::from_rgba_unmultiplied(
                            size,
                            rgba.as_raw(),
                        ))
                    })
                    .map_err(|e| format!("Could not read image {}: {e}", path.display())),
            },
        ) {
            Ok(rx) => {
                self.pending_attach_image = Some(rx);
            }
            Err(e) => {
                self.error = Some(format!("Could not start file picker: {e}"));
            }
        }
    }

    /// Compute live context-aware attachment recommendations for the current
    /// form fields and privacy locks.
    pub fn live_recommendations(&self) -> AttachmentRecommendations {
        recommend_attachments(
            self.entry_point,
            self.chat_signals.as_ref(),
            &self.title,
            &self.description,
            self.chat_log_json.is_some(),
            self.ai_privacy_mode,
            self.locked_sovereign,
        )
    }

    /// Apply 1-click "Include recommended" checkboxes for all available
    /// recommended attachments.
    pub fn apply_recommended(&mut self, recs: &AttachmentRecommendations) {
        if self.locked_sovereign || recs.nda_locked {
            self.enforce_nda_lock();
            return;
        }
        if recs.recommend_chat_log.is_some() && self.chat_log_json.is_some() {
            self.include_chat_log = true;
        }
        if recs.recommend_screenshot.is_some() && self.screenshot.is_some() {
            self.include_screenshot = true;
        }
        if recs.recommend_repro.is_some()
            && self.repro_bundle_json.is_some()
            && check_reproducer_upload_allowed(self.ai_privacy_mode, self.locked_sovereign).is_ok()
        {
            self.include_repro = true;
        }
    }

    fn enforce_nda_lock(&mut self) {
        if self.locked_sovereign {
            self.include_screenshot = false;
            self.include_chat_log = false;
            self.include_repro = false;
        }
    }

    fn repro_allowed(&self) -> bool {
        check_reproducer_upload_allowed(self.ai_privacy_mode, self.locked_sovereign).is_ok()
    }

    /// Build the exact wire [`CreateFeedbackIssueRequest`] to be uploaded (or
    /// archived locally), applying NDA locks and baking annotated PNG pixels.
    pub fn build_request(&mut self) -> Result<CreateFeedbackIssueRequest, String> {
        self.enforce_nda_lock();
        let screenshot_png_b64 = if !self.locked_sovereign && self.include_screenshot {
            if let Some(shot) = &mut self.screenshot {
                let (png, _, _) = shot.baked_cached()?;
                Some(base64::engine::general_purpose::STANDARD.encode(png))
            } else {
                None
            }
        } else {
            None
        };
        let chat_log_json = if !self.locked_sovereign && self.include_chat_log {
            self.chat_log_json.clone()
        } else {
            None
        };
        let repro_bundle_json =
            if !self.locked_sovereign && self.include_repro && self.repro_allowed() {
                self.repro_bundle_json.clone()
            } else {
                None
            };
        let req = CreateFeedbackIssueRequest {
            category: self.category,
            entry_point: self.entry_point,
            title: self.title.trim().to_owned(),
            description: self.description.trim().to_owned(),
            app_version: self.app_version.clone(),
            git_sha: self.git_sha.clone(),
            os: self.os.clone(),
            gpu_backend: self.gpu_backend.clone(),
            workspace: self.workspace.clone(),
            open_panels: self.open_panels.clone(),
            recent_actions: self.recent_actions.clone(),
            ai_run_id: if self.locked_sovereign {
                None
            } else {
                self.ai_run_id.clone()
            },
            ai_privacy_mode: Some(self.ai_privacy_mode.as_str().to_owned()),
            chat_log_json,
            screenshot_png_b64,
            repro_bundle_json,
        };
        Ok(req)
    }

    /// Format a clean Markdown report for offline copy or local `.zip` bundle.
    pub fn format_markdown(&self) -> String {
        let title = if self.title.trim().is_empty() {
            "(untitled issue)"
        } else {
            self.title.trim()
        };
        let desc = if self.description.trim().is_empty() {
            "(no description)"
        } else {
            self.description.trim()
        };
        let panels = if self.open_panels.is_empty() {
            "none".to_owned()
        } else {
            self.open_panels.join(", ")
        };
        let actions = if self.recent_actions.is_empty() {
            "none".to_owned()
        } else {
            self.recent_actions.join(" -> ")
        };
        let gpu = self.gpu_backend.as_deref().unwrap_or("unknown");
        let mut out = format!(
            "# [{}] {title}\n\n{desc}\n\n## Environment\n- App version: `{}` (`{}`)\n- OS: `{}`\n- GPU: `{gpu}`\n- Workspace: `{}`\n- Entry point: `{}`\n- Open panels: `{panels}`\n- Recent actions: `{actions}`\n- AI privacy mode: `{}` (NDA lock: `{}`)\n",
            self.category.display_label(),
            self.app_version,
            self.git_sha,
            self.os,
            self.workspace,
            self.entry_point.as_str(),
            self.ai_privacy_mode.as_str(),
            self.locked_sovereign,
        );
        if let Some(run_id) = &self.ai_run_id
            && !self.locked_sovereign
        {
            out.push_str(&format!("- AI run ID: `{run_id}`\n"));
        }
        out.push_str("\n## Attachments\n");
        out.push_str(&format!(
            "- Annotated screenshot: {}\n",
            if self.include_screenshot && self.screenshot.is_some() && !self.locked_sovereign {
                "included"
            } else {
                "not included"
            }
        ));
        out.push_str(&format!(
            "- Redacted AI chat log: {}\n",
            if self.include_chat_log && self.chat_log_json.is_some() && !self.locked_sovereign {
                "included"
            } else {
                "not included"
            }
        ));
        out.push_str(&format!(
            "- Anonymized board geometry: {}\n",
            if self.include_repro
                && self.repro_bundle_json.is_some()
                && !self.locked_sovereign
                && self.repro_allowed()
            {
                "included"
            } else {
                "not included"
            }
        ));
        out
    }

    /// Build a complete uncompressed STORE `.zip` archive in memory for offline
    /// saving (`report.md`, `payload.json`, and opt-in attachments).
    pub fn build_local_zip_bytes(&mut self) -> Result<Vec<u8>, String> {
        let req = self.build_request()?;
        let md = self.format_markdown();
        let mut entries: Vec<(&str, Vec<u8>)> = Vec::new();
        entries.push(("report.md", md.into_bytes()));
        let payload_json = serde_json::to_vec_pretty(&req)
            .map_err(|e| format!("failed to serialize payload JSON: {e}"))?;
        entries.push(("payload.json", payload_json));
        if !self.locked_sovereign
            && self.include_screenshot
            && let Some(shot) = &mut self.screenshot
        {
            let (png, _, _) = shot.baked_cached()?;
            entries.push(("screenshot.png", png.to_vec()));
        }
        if !self.locked_sovereign
            && self.include_chat_log
            && let Some(log) = &self.chat_log_json
        {
            entries.push(("chat_log.json", log.as_bytes().to_vec()));
        }
        if !self.locked_sovereign
            && self.include_repro
            && self.repro_allowed()
            && let Some(repro) = &self.repro_bundle_json
        {
            entries.push(("repro_bundle.json", repro.as_bytes().to_vec()));
        }
        let borrowed: Vec<(&str, &[u8])> = entries
            .iter()
            .map(|(name, data)| (*name, data.as_slice()))
            .collect();
        Ok(write_store_zip(&borrowed))
    }

    fn inspect_payload_preview(&mut self) -> String {
        let mut screenshot_info = None;
        if !self.locked_sovereign
            && self.include_screenshot
            && let Some(shot) = &mut self.screenshot
            && let Ok((png, w, h)) = shot.baked_cached()
        {
            screenshot_info = Some(format!(
                "<annotated PNG {w}x{h}, {} ({} annotation(s))>",
                format_bytes(png.len()),
                shot.annotations.len()
            ));
        }
        let chat_preview = if !self.locked_sovereign && self.include_chat_log {
            self.chat_log_json
                .as_ref()
                .map(|s| format!("<redacted JSON, {}>", format_bytes(s.len())))
        } else {
            None
        };
        let repro_preview = if !self.locked_sovereign && self.include_repro && self.repro_allowed()
        {
            self.repro_bundle_json
                .as_ref()
                .map(|s| format!("<anonymized geometry JSON, {}>", format_bytes(s.len())))
        } else {
            None
        };
        let preview = serde_json::json!({
            "category": self.category,
            "entry_point": self.entry_point,
            "title": self.title.trim(),
            "description": self.description.trim(),
            "app_version": self.app_version,
            "git_sha": self.git_sha,
            "os": self.os,
            "gpu_backend": self.gpu_backend,
            "workspace": self.workspace,
            "open_panels": self.open_panels,
            "recent_actions": self.recent_actions,
            "ai_run_id": if self.locked_sovereign { None } else { self.ai_run_id.as_ref() },
            "ai_privacy_mode": self.ai_privacy_mode.as_str(),
            "chat_log_json": chat_preview,
            "screenshot_png_b64": screenshot_info,
            "repro_bundle_json": repro_preview,
        });
        serde_json::to_string_pretty(&preview).unwrap_or_else(|_| "{}".to_owned())
    }

    /// Poll background submission / zip export / screenshot channels without
    /// drawing the modal or probing the OS keychain.
    /// Returns a confirmation toast message when a report succeeds.
    pub fn poll_pending(&mut self, ctx: &egui::Context) -> Option<String> {
        let mut toast = None;
        if let Some(rx) = &self.pending_submit
            && let Ok(result) = rx.try_recv()
        {
            self.pending_submit = None;
            self.submitting = false;
            match result {
                Ok(receipt) => {
                    self.error = None;
                    let msg = format!("Report {} submitted — thank you!", receipt.id);
                    self.status_note = Some(msg.clone());
                    self.submitted = Some(receipt);
                    toast = Some(msg);
                }
                Err(why) => {
                    self.error = Some(why);
                }
            }
        }
        if let Some(rx) = &self.pending_zip {
            match rx.try_recv() {
                Ok(result) => {
                    self.pending_zip = None;
                    self.saving_zip = false;
                    match result {
                        Ok(Some(path)) => {
                            self.error = None;
                            self.status_note =
                                Some(format!("Saved local report archive to {path}"));
                        }
                        Ok(None) => {}
                        Err(why) => {
                            self.error = Some(why);
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_zip = None;
                    self.saving_zip = false;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(rx) = &self.pending_screenshot {
            match rx.try_recv() {
                Ok(image) => {
                    self.set_screenshot((*image).clone());
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_screenshot = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint();
                }
            }
        }
        if let Some(rx) = &self.pending_attach_image {
            match rx.try_recv() {
                Ok(Ok(Some(image))) => {
                    self.pending_attach_image = None;
                    self.set_screenshot(image);
                }
                Ok(Ok(None)) => {
                    self.pending_attach_image = None;
                }
                Ok(Err(why)) => {
                    self.pending_attach_image = None;
                    self.error = Some(why);
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending_attach_image = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        toast
    }

    /// Poll background submission / zip export and draw the modal when open.
    /// Returns a confirmation toast message when a report succeeds.
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        signed_in: bool,
        registry_url: &str,
    ) -> Option<String> {
        let toast = self.poll_pending(ctx);

        if !self.open {
            return toast;
        }

        self.enforce_nda_lock();
        let recs = self.live_recommendations();
        let repro_allowed = self.repro_allowed();

        let mut start_submit = false;
        let mut copy_markdown = false;
        let mut save_zip = false;
        let mut apply_recs = false;
        let mut attach_image = false;

        let scroll_max_h = (ctx.content_rect().height() - 210.0).clamp(260.0, 680.0);
        let closed = ui_kit::Window::new(
            egui::Id::unique("app-feedback-issue-modal"),
            "help",
            "Report Issue",
        )
        .cards(1.85)
        .show_body(ctx, |ui| {
            if let Some(receipt) = &self.submitted {
                kit::status(
                    ui,
                    &format!(
                        "Report {} submitted — thank you!{}",
                        receipt.id,
                        if receipt.anonymous {
                            " (submitted anonymously)"
                        } else {
                            ""
                        }
                    ),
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

            let t = Tokens::get();
            let scrollbar_right_pad = (ui.spacing().scroll.bar_width
                + ui.spacing().scroll.bar_inner_margin
                + t.space_8)
                .ceil() as i8;
            egui::ScrollArea::vertical()
                .id_salt("feedback-modal-scroll")
                .max_height(scroll_max_h)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 0,
                            right: scrollbar_right_pad,
                            top: 0,
                            bottom: t.space_8 as i8,
                        })
                        .show(ui, |ui| {

                    if self.locked_sovereign {
                        kit::warning_row(
                            ui,
                            "NDA / EU Sovereign lock is active on this project. Screenshot, AI chat log, and board geometry attachments are disabled — only your text, app/OS version, and safe UI command tokens can be sent.",
                        );
                        ui.add_space(6.0);
                    }

                    // Category, Title, Description.
                    let options: Vec<(FeedbackCategory, String)> = FeedbackCategory::ALL
                        .iter()
                        .map(|&c| (c, c.display_label().to_owned()))
                        .collect();
                    kit::row(ui, "Category", |ui| {
                        kit::dropdown(ui, "feedback-category", &mut self.category, &options);
                    });

                    kit::row(ui, "Title", |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.title)
                                .hint_text("Short summary of what happened")
                                .char_limit(MAX_FEEDBACK_TITLE)
                                .desired_width(ui.available_width()),
                        );
                    });

                    ui.add_space(4.0);
                    kit::note(ui, "Description");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.description)
                            .hint_text(
                                "What you expected vs. what happened, and any steps to reproduce…",
                            )
                            .desired_rows(3)
                            .char_limit(MAX_FEEDBACK_DESCRIPTION)
                            .desired_width(ui.available_width()),
                    );

                    // Live Smart Recommendation Banner for AI Chat (or unchecked recs).
                    let missing_chat = recs.recommend_chat_log.is_some()
                        && self.chat_log_json.is_some()
                        && !self.include_chat_log;
                    let missing_shot = recs.recommend_screenshot.is_some()
                        && self.screenshot.is_some()
                        && !self.include_screenshot;
                    let missing_repro = recs.recommend_repro.is_some()
                        && self.repro_bundle_json.is_some()
                        && repro_allowed
                        && !self.include_repro;
                    let is_chat_entry = matches!(
                        self.entry_point,
                        FeedbackEntryPoint::AiChatTurn | FeedbackEntryPoint::AiChatHeader
                    );
                    if !self.locked_sovereign
                        && (missing_chat || missing_shot || missing_repro)
                        && (is_chat_entry || missing_repro)
                    {
                        ui.add_space(6.0);
                        let t = Tokens::get();
                        egui::Frame::NONE
                            .fill(t.panel)
                            .stroke(egui::Stroke::new(1.0, t.accent))
                            .corner_radius(t.radius_md)
                            .inner_margin(egui::Margin::same(t.space_8 as i8))
                            .show(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("Recommended attachments for this report")
                                        .font(type_face::semibold(t.font_small))
                                        .color(t.text),
                                );
                                if missing_chat
                                    && let Some(reason) = &recs.recommend_chat_log
                                {
                                    kit::note(ui, reason);
                                }
                                if missing_shot
                                    && let Some(reason) = &recs.recommend_screenshot
                                {
                                    kit::note(ui, reason);
                                }
                                if missing_repro
                                    && let Some(reason) = &recs.recommend_repro
                                {
                                    kit::note(ui, reason);
                                }
                                ui.add_space(4.0);
                                if ui_kit::button(ui, "Include recommended", Button::Small)
                                    .clicked()
                                {
                                    apply_recs = true;
                                }
                            });
                    }

                    ui.add_space(6.0);
                    kit::section(ui, "feedback-attachments", "Attachments", true, None, |ui| {
                        kit::note(
                            ui,
                            &format!(
                                "Always included: app {} ({}), {}, workspace '{}', and {} safe UI action token(s) (no net names, part values, or paths).",
                                self.app_version,
                                self.git_sha,
                                self.os,
                                self.workspace,
                                self.recent_actions.len()
                            ),
                        );

                        // Annotated screenshot opt-in.
                        if self.locked_sovereign {
                            let mut off = false;
                            ui.add_enabled_ui(false, |ui| {
                                kit::check(ui, "Include annotated screenshot (locked by NDA)", &mut off);
                            });
                        } else if self.screenshot.is_some() {
                            let size_label = self
                                .screenshot
                                .as_mut()
                                .and_then(|s| s.baked_cached().ok())
                                .map(|(b, w, h)| format!(" ({w}x{h}, {})", format_bytes(b.len())))
                                .unwrap_or_default();
                            let label = format!("Include annotated screenshot{size_label}");
                            kit::check(ui, &label, &mut self.include_screenshot);
                            if self.include_screenshot
                                && let Some(shot) = &mut self.screenshot
                            {
                                render_screenshot_editor(ui, ctx, shot, &mut self.tool);
                            }
                        } else {
                            let msg = if self.pending_screenshot.is_some() {
                                "Capturing window screenshot…"
                            } else {
                                "No window screenshot captured yet."
                            };
                            kit::note(ui, msg);
                            ui.horizontal_wrapped(|ui| {
                                if ui_kit::button(ui, "Capture screenshot", Button::Small)
                                    .on_hover_text("Hide this dialog briefly and capture the window framebuffer")
                                    .clicked()
                                {
                                    self.recapture_requested = true;
                                }
                                let attach_label = if self.pending_attach_image.is_some() {
                                    "Choosing image…"
                                } else {
                                    "Attach image…"
                                };
                                if ui_kit::button(
                                    ui,
                                    attach_label,
                                    Button::Enabled(self.pending_attach_image.is_none()),
                                )
                                .on_hover_text("Attach a PNG, JPEG, or WebP screenshot from disk")
                                .clicked()
                                {
                                    attach_image = true;
                                }
                            });
                        }

                        // Redacted AI chat & tool log opt-in.
                        if self.locked_sovereign {
                            let mut off = false;
                            ui.add_enabled_ui(false, |ui| {
                                kit::check(
                                    ui,
                                    "Include redacted AI chat & tool log (locked by NDA)",
                                    &mut off,
                                );
                            });
                        } else if let Some(log) = &self.chat_log_json {
                            let label = format!(
                                "Include redacted AI chat & tool log ({})",
                                format_bytes(log.len())
                            );
                            kit::check(ui, &label, &mut self.include_chat_log);
                        }

                        // Anonymized board geometry opt-in.
                        if self.locked_sovereign {
                            let mut off = false;
                            ui.add_enabled_ui(false, |ui| {
                                kit::check(
                                    ui,
                                    "Include anonymized board geometry (locked by NDA)",
                                    &mut off,
                                );
                            });
                        } else if let Some(repro) = &self.repro_bundle_json {
                            if repro_allowed {
                                let label = format!(
                                    "Include anonymized board geometry — no net or part names ({})",
                                    format_bytes(repro.len())
                                );
                                kit::check(ui, &label, &mut self.include_repro);
                            } else {
                                let mut off = false;
                                ui.add_enabled_ui(false, |ui| {
                                    kit::check(
                                        ui,
                                        "Include anonymized board geometry (disabled in EU Sovereign mode)",
                                        &mut off,
                                    );
                                });
                            }
                        }
                    });

                    // Expandable payload inspector.
                    ui.add_space(4.0);
                    kit::section(
                        ui,
                        "feedback-inspect-payload",
                        "Inspect payload…",
                        false,
                        None,
                        |ui| {
                            let preview = self.inspect_payload_preview();
                            egui::Frame::group(ui.style())
                                .fill(ui.visuals().extreme_bg_color)
                                .show(ui, |ui| {
                                    egui::ScrollArea::vertical()
                                        .id_salt("feedback-payload-json-scroll")
                                        .min_scrolled_height(120.0)
                                        .max_height(200.0)
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            ui.set_min_width(ui.available_width());
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(preview).monospace(),
                                                )
                                                .wrap_mode(egui::TextWrapMode::Wrap)
                                                .selectable(true),
                                            );
                                        });
                                });
                        },
                    );

                    if !signed_in {
                        ui.add_space(4.0);
                        kit::note(
                            ui,
                            "Unsigned — anonymous reports are rate-limited per IP. Sign in to Sparksmith Hub for higher limits and follow-up.",
                        );
                    }
                    ui.add_space(10.0);
                        });
                });

            // Pinned footer outside the ScrollArea so expanding "Inspect payload…"
            // never pushes primary actions off-screen (Beta.2 QA P1-11 / P2-7).
            kit::rule(ui);
            if let Some(note) = &self.status_note {
                ui.add_space(4.0);
                kit::status(ui, note, kit::Tone::Note);
            }
            if let Some(why) = &self.error {
                ui.add_space(4.0);
                kit::refusal_wrapped(ui, why);
            }
            ui.add_space(6.0);
            let ready = !self.submitting
                && !self.title.trim().is_empty()
                && !self.description.trim().is_empty();
            let send_label = if self.submitting {
                "Sending…"
            } else if signed_in {
                "Send Report"
            } else {
                "Send Anonymously"
            };
            kit::actions(ui, |ui| {
                if kit::primary(ui, send_label, ready).clicked() {
                    start_submit = true;
                }
                if ui_kit::button(ui, "Copy Markdown", Button::Normal)
                    .on_hover_text("Copy the issue report as Markdown to your clipboard")
                    .clicked()
                {
                    copy_markdown = true;
                }
                let zip_label = if self.saving_zip {
                    "Saving .zip…"
                } else {
                    "Save Local .zip"
                };
                if ui_kit::button(ui, zip_label, Button::Enabled(!self.saving_zip))
                    .on_hover_text("Save the report, JSON payload, and selected attachments as a local .zip archive")
                    .clicked()
                {
                    save_zip = true;
                }
                if ui_kit::button(ui, "Cancel", Button::Normal)
                    .on_hover_text("Close without sending (Esc)")
                    .clicked()
                {
                    self.open = false;
                }
            });
        });

        if attach_image {
            self.start_attach_image(ctx);
        }

        if closed {
            self.open = false;
        }
        if apply_recs {
            self.apply_recommended(&recs);
        }
        if copy_markdown {
            ctx.copy_text(self.format_markdown());
            self.status_note = Some("Copied issue report Markdown to clipboard.".to_owned());
            self.error = None;
        }
        if save_zip {
            match self.build_local_zip_bytes() {
                Ok(zip_bytes) => {
                    let dialog = crate::file_picker::dialog(ctx)
                        .set_title("Save issue report archive")
                        .add_filter("ZIP archive", &["zip"])
                        .set_file_name("sparksmith-issue-report.zip");
                    match crate::file_picker::save_file_then(
                        ctx,
                        dialog,
                        "sparksmith-feedback-zip",
                        move |picked| match picked {
                            Some(path) => {
                                let path = crate::file_ui::chosen(path);
                                std::fs::write(&path, &zip_bytes)
                                    .map(|()| Some(path.display().to_string()))
                                    .map_err(|e| format!("Could not write zip archive: {e}"))
                            }
                            None => Ok(None),
                        },
                    ) {
                        Ok(rx) => {
                            self.saving_zip = true;
                            self.error = None;
                            self.pending_zip = Some(rx);
                        }
                        Err(e) => {
                            self.error = Some(format!("Could not start file picker: {e}"));
                        }
                    }
                }
                Err(why) => {
                    self.error = Some(why);
                }
            }
        }
        if start_submit {
            match self.build_request() {
                Ok(req) => {
                    if let Err(err) = req.check() {
                        self.error = Some(err.to_string());
                        return toast;
                    }
                    self.submitting = true;
                    self.error = None;
                    self.status_note = Some("Submitting report…".to_owned());
                    let url = registry_url.to_owned();
                    let wake = ctx.clone();
                    let (tx, rx) = mpsc::channel();
                    self.pending_submit = Some(rx);
                    std::thread::spawn(move || {
                        let token = keys::account_token_get(&url).ok().flatten();
                        let res = submit_feedback_issue(&url, token, &req);
                        let _ = tx.send(res);
                        wake.request_repaint();
                    });
                }
                Err(why) => {
                    self.error = Some(why);
                }
            }
        }

        toast
    }
}

fn render_screenshot_editor(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    shot: &mut FeedbackScreenshot,
    tool: &mut AnnotationTool,
) {
    let t = Tokens::get();
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = t.space_6;
        let hl_style = if *tool == AnnotationTool::Highlight {
            Button::SmallSelected
        } else {
            Button::Small
        };
        if ui_kit::button(ui, "Highlight (Red)", hl_style)
            .on_hover_text("Click and drag on the screenshot to draw a red callout box")
            .clicked()
        {
            *tool = AnnotationTool::Highlight;
        }
        let red_style = if *tool == AnnotationTool::Redact {
            Button::SmallSelected
        } else {
            Button::Small
        };
        if ui_kit::button(ui, "Redact (Black)", red_style)
            .on_hover_text(
                "Click and drag to permanently black out sensitive regions before upload",
            )
            .clicked()
        {
            *tool = AnnotationTool::Redact;
        }
        if ui_kit::button(
            ui,
            "Undo box",
            Button::Enabled(!shot.annotations.is_empty()),
        )
        .clicked()
        {
            shot.undo();
        }
        if ui_kit::button(ui, "Clear", Button::Enabled(!shot.annotations.is_empty())).clicked() {
            shot.clear();
        }
    });

    let tex_id = shot.ensure_texture(ctx).id();
    let raw_w = (shot.raw.width().max(1)) as f32;
    let raw_h = (shot.raw.height().max(1)) as f32;
    let max_w = ui.available_width().clamp(240.0, 560.0);
    let max_h = 200.0f32;
    let scale = (max_w / raw_w).min(max_h / raw_h).min(1.0);
    let disp_size = egui::vec2((raw_w * scale).max(64.0), (raw_h * scale).max(48.0));

    let (rect, response) = ui.allocate_exact_size(disp_size, egui::Sense::click_and_drag());
    let painter = ui.painter_at(rect);
    let uv = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    painter.image(tex_id, rect, uv, egui::Color32::WHITE);

    let to_norm = |pos: egui::Pos2| {
        clamp_norm_pos(egui::pos2(
            (pos.x - rect.min.x) / rect.width().max(1.0),
            (pos.y - rect.min.y) / rect.height().max(1.0),
        ))
    };
    let to_screen = |r: egui::Rect| {
        let r = clamp_norm_rect(r);
        egui::Rect::from_min_max(
            egui::pos2(
                rect.min.x + r.min.x * rect.width(),
                rect.min.y + r.min.y * rect.height(),
            ),
            egui::pos2(
                rect.min.x + r.max.x * rect.width(),
                rect.min.y + r.max.y * rect.height(),
            ),
        )
    };

    if response.drag_started()
        && let Some(pos) = response.interact_pointer_pos()
    {
        let n = to_norm(pos);
        shot.drag_start = Some(n);
        shot.drag_current = Some(n);
    }
    if response.dragged()
        && let Some(pos) = response.interact_pointer_pos()
    {
        shot.drag_current = Some(to_norm(pos));
    }
    if response.drag_stopped()
        && let (Some(a), Some(b)) = (shot.drag_start.take(), shot.drag_current.take())
    {
        let norm = clamp_norm_rect(egui::Rect::from_two_pos(a, b));
        let screen = to_screen(norm);
        if screen.width() >= 4.0 && screen.height() >= 4.0 {
            let ann = match *tool {
                AnnotationTool::Highlight => ScreenshotAnnotation::HighlightRect(norm),
                AnnotationTool::Redact => ScreenshotAnnotation::RedactRect(norm),
            };
            shot.push_annotation(ann);
        }
    }

    let highlight_color = egui::Color32::from_rgb(0xEF, 0x44, 0x44);
    for ann in &shot.annotations {
        let srect = to_screen(ann.normalized_rect());
        match ann {
            ScreenshotAnnotation::HighlightRect(_) => {
                painter.rect_stroke(
                    srect,
                    0.0,
                    egui::Stroke::new(3.0, highlight_color),
                    egui::StrokeKind::Inside,
                );
            }
            ScreenshotAnnotation::RedactRect(_) => {
                painter.rect_filled(srect, 0.0, egui::Color32::BLACK);
            }
        }
    }
    if let (Some(a), Some(b)) = (shot.drag_start, shot.drag_current) {
        let srect = to_screen(egui::Rect::from_two_pos(a, b));
        match *tool {
            AnnotationTool::Highlight => {
                painter.rect_stroke(
                    srect,
                    0.0,
                    egui::Stroke::new(3.0, highlight_color),
                    egui::StrokeKind::Inside,
                );
            }
            AnnotationTool::Redact => {
                painter.rect_filled(srect, 0.0, egui::Color32::BLACK);
            }
        }
    }
    painter.rect_stroke(
        rect,
        0.0,
        egui::Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );
}

fn truncate_short(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_owned()
}

fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Standard IEEE 802.3 CRC-32 for PKZIP STORE entries (zero unsafe code, zero
/// external crates).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320u32 & mask);
        }
    }
    !crc
}

/// Write a standard uncompressed PKZIP (STORE, method 0) archive in memory.
pub fn write_store_zip(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    let mut count = 0u16;

    for &(name, data) in entries {
        let name_bytes = name.as_bytes();
        let Ok(name_len) = u16::try_from(name_bytes.len()) else {
            continue;
        };
        let Ok(data_len) = u32::try_from(data.len()) else {
            continue;
        };
        let Ok(local_offset) = u32::try_from(out.len()) else {
            continue;
        };
        let checksum = crc32(data);

        // Local file header (30 bytes + filename).
        out.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed (2.0)
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 filename flag
        out.extend_from_slice(&0u16.to_le_bytes()); // compression method: STORE
        out.extend_from_slice(&0u16.to_le_bytes()); // mod time
        out.extend_from_slice(&0u16.to_le_bytes()); // mod date
        out.extend_from_slice(&checksum.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes()); // compressed size
        out.extend_from_slice(&data_len.to_le_bytes()); // uncompressed size
        out.extend_from_slice(&name_len.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra field len
        out.extend_from_slice(name_bytes);
        out.extend_from_slice(data);

        // Central directory header (46 bytes + filename).
        central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 flag
        central.extend_from_slice(&0u16.to_le_bytes()); // STORE
        central.extend_from_slice(&0u16.to_le_bytes()); // mod time
        central.extend_from_slice(&0u16.to_le_bytes()); // mod date
        central.extend_from_slice(&checksum.to_le_bytes());
        central.extend_from_slice(&data_len.to_le_bytes());
        central.extend_from_slice(&data_len.to_le_bytes());
        central.extend_from_slice(&name_len.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra len
        central.extend_from_slice(&0u16.to_le_bytes()); // comment len
        central.extend_from_slice(&0u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&local_offset.to_le_bytes());
        central.extend_from_slice(name_bytes);

        count = count.saturating_add(1);
    }

    let cd_offset = u32::try_from(out.len()).unwrap_or(u32::MAX);
    let cd_size = u32::try_from(central.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&central);

    // End of central directory record (22 bytes).
    out.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk number
    out.extend_from_slice(&0u16.to_le_bytes()); // cd start disk
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment len
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_hub_contract::feedback::PNG_MAGIC;

    fn sample_context(entry_point: FeedbackEntryPoint, locked_sovereign: bool) -> FeedbackContext {
        let img = egui::ColorImage::filled([120, 80], egui::Color32::from_rgb(200, 210, 220));
        FeedbackContext {
            entry_point,
            default_category: if matches!(
                entry_point,
                FeedbackEntryPoint::AiChatTurn | FeedbackEntryPoint::AiChatHeader
            ) {
                FeedbackCategory::AiAssistant
            } else {
                FeedbackCategory::UiUx
            },
            app_version: "0.1.0-beta.2".into(),
            git_sha: "728857ac".into(),
            os: "linux".into(),
            gpu_backend: Some("Vulkan / Test".into()),
            workspace: "pcb".into(),
            open_panels: vec!["browser".into()],
            recent_actions: vec!["workspace:pcb".into(), "cmd:app.report_issue".into()],
            ai_run_id: Some("run_test_1".into()),
            ai_privacy_mode: AiPrivacyMode::EuHybrid,
            locked_sovereign,
            chat_signals: Some(ChatTurnSignals {
                tool_names: vec!["pcb.autoroute".into()],
                tool_error_count: 2,
                has_repair_card: true,
                open_nets: 3,
                ..Default::default()
            }),
            chat_log_json: Some(r#"{"items":[{"kind":"you","text":"route"}]}"#.into()),
            repro_bundle_json: Some(r#"{"schema_version":1}"#.into()),
            screenshot: Some(img),
        }
    }

    #[test]
    fn ui_action_trail_caps_at_12_and_rejects_paths_and_pii() {
        let mut trail = UiActionTrail::default();
        trail.record("/home/alice/secret-board.sparksmith");
        trail.record("C:\\Users\\bob\\nda.sparksmith");
        trail.record("alice@example.com");
        assert!(trail.is_empty());

        for i in 0..16 {
            trail.record(format!("cmd:step-{i}"));
        }
        assert_eq!(trail.len(), MAX_FEEDBACK_ACTIONS);
        let snap = trail.snapshot();
        assert_eq!(snap.first().map(String::as_str), Some("cmd:step-4"));
        assert_eq!(snap.last().map(String::as_str), Some("cmd:step-15"));
    }

    #[test]
    fn bake_annotated_png_irreversibly_blacks_out_redactions_and_paints_red_highlights()
    -> Result<(), String> {
        let img = egui::ColorImage::filled([100, 100], egui::Color32::from_rgb(240, 240, 240));
        let mut shot = FeedbackScreenshot::new(img);
        shot.push_annotation(ScreenshotAnnotation::HighlightRect(
            egui::Rect::from_min_max(egui::pos2(0.10, 0.10), egui::pos2(0.40, 0.40)),
        ));
        shot.push_annotation(ScreenshotAnnotation::RedactRect(egui::Rect::from_min_max(
            egui::pos2(0.50, 0.50),
            egui::pos2(0.90, 0.90),
        )));

        let png = shot.bake_annotated_png()?;
        assert!(png.starts_with(PNG_MAGIC));

        let decoded = image::load_from_memory(&png)
            .map_err(|e| e.to_string())?
            .to_rgba8();
        assert_eq!(decoded.dimensions(), (100, 100));

        // Red highlight border at (10, 10).
        assert_eq!(decoded.get_pixel(10, 10).0, HIGHLIGHT_RGBA);
        // Interior of highlight untouched.
        assert_eq!(decoded.get_pixel(25, 25).0, [240, 240, 240, 255]);
        // Every pixel inside redaction rectangle is strictly solid black (0,0,0,255).
        for y in 50..90 {
            for x in 50..90 {
                assert_eq!(
                    decoded.get_pixel(x, y).0,
                    REDACT_RGBA,
                    "redacted pixel ({x},{y}) was not strictly black"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn modal_defaults_nda_lock_anonymous_label_and_local_zip() -> Result<(), String> {
        // 1. HelpMenu auto-checks screenshot when unlocked.
        let mut modal = FeedbackModal::default();
        modal.open(sample_context(FeedbackEntryPoint::HelpMenu, false));
        assert!(modal.open);
        assert!(modal.include_screenshot);
        assert!(!modal.include_chat_log);
        assert!(!modal.include_repro);

        // 2. AI Chat starts with all attachments unchecked and recommends all 3.
        modal.open(sample_context(FeedbackEntryPoint::AiChatTurn, false));
        assert!(!modal.include_screenshot);
        assert!(!modal.include_chat_log);
        assert!(!modal.include_repro);
        let recs = modal.live_recommendations();
        assert!(recs.recommend_chat_log.is_some());
        assert!(recs.recommend_screenshot.is_some());
        assert!(recs.recommend_repro.is_some());
        modal.apply_recommended(&recs);
        assert!(modal.include_chat_log);
        assert!(modal.include_screenshot);
        assert!(modal.include_repro);

        // Local ZIP builds cleanly with standard PKZIP headers.
        modal.title = "Autoroute left open nets".into();
        modal.description = "SPI bus remained unrouted after pass 3.".into();
        let zip = modal.build_local_zip_bytes()?;
        assert!(zip.starts_with(&[0x50, 0x4B, 0x03, 0x04]));
        assert!(zip.windows(4).any(|w| w == [0x50, 0x4B, 0x01, 0x02]));
        assert!(zip.windows(4).any(|w| w == [0x50, 0x4B, 0x05, 0x06]));
        let zip_str = String::from_utf8_lossy(&zip);
        assert!(zip_str.contains("report.md"));
        assert!(zip_str.contains("payload.json"));
        assert!(zip_str.contains("screenshot.png"));
        assert!(zip_str.contains("chat_log.json"));
        assert!(zip_str.contains("repro_bundle.json"));

        // 3. Signed-out UI renders "Send Anonymously", NDA lock disables attachments.
        let ctx = egui::Context::default();
        sparksmith_ui::fonts::setup_bundled_fonts(&ctx);
        let mut nda_modal = FeedbackModal::default();
        nda_modal.open(sample_context(FeedbackEntryPoint::HelpMenu, true));
        assert!(nda_modal.locked_sovereign);
        assert!(!nda_modal.include_screenshot);
        assert!(nda_modal.screenshot.is_none());
        assert!(nda_modal.chat_log_json.is_none());
        assert!(nda_modal.repro_bundle_json.is_none());

        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 900.0),
            )),
            ..Default::default()
        };
        let _ = crate::test_frame::run(&ctx, input(), |_| {
            let _ = nda_modal.show(&ctx, false, "https://hub.sparksmith.io");
        });
        let output = crate::test_frame::run(&ctx, input(), |_| {
            let _ = nda_modal.show(&ctx, false, "https://hub.sparksmith.io");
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
            texts.iter().any(|t| t.contains("Send Anonymously")),
            "expected 'Send Anonymously' button when signed out: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("NDA / EU Sovereign lock")),
            "expected NDA lock banner: {texts:?}"
        );

        // 4. Late-arriving screenshot through pending receiver populates live
        //    even after the modal opened without a screenshot (Beta.2 QA P1-11).
        let mut late_modal = FeedbackModal::default();
        let mut ctx_no_shot = sample_context(FeedbackEntryPoint::HelpMenu, false);
        ctx_no_shot.screenshot = None;
        late_modal.open(ctx_no_shot);
        assert!(late_modal.screenshot.is_none());
        let (tx, rx) = mpsc::channel();
        late_modal.attach_pending_screenshot(rx);
        let _ = crate::test_frame::run(&ctx, input(), |_| {
            let _ = late_modal.show(&ctx, false, "https://hub.sparksmith.io");
        });
        assert!(late_modal.screenshot.is_none());
        let delayed_img = Arc::new(egui::ColorImage::filled([32, 24], egui::Color32::DARK_BLUE));
        tx.send(delayed_img).map_err(|e| e.to_string())?;
        let _ = crate::test_frame::run(&ctx, input(), |_| {
            let _ = late_modal.show(&ctx, false, "https://hub.sparksmith.io");
        });
        assert!(
            late_modal.screenshot.is_some() && late_modal.include_screenshot,
            "late-arriving screenshot must populate modal live and enable annotation"
        );
        Ok(())
    }

    #[test]
    fn exported_bug_report_zip_has_zero_unredacted_chat_log_leaks() -> Result<(), String> {
        use sparksmith_assist::feedback::ChatLogRedactor;
        use sparksmith_core::ids::{DefinitionId, Revision};
        use sparksmith_core::library::{DefinitionMeta, PartDefinition, Published};
        use sparksmith_core::model::{Net, Project};
        use std::path::Path;

        let mut project = Project {
            name: "SparkBench".into(),
            ..Default::default()
        };
        project.nets.extend([
            Net {
                id: 1,
                name: "VBUS_PD".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 2,
                name: "USB_DM".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 3,
                name: "QSPI".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 4,
                name: "OUT_LED_DRV".into(),
                terminals: Vec::new(),
            },
            Net {
                id: 5,
                name: "CAN_BUS".into(),
                terminals: Vec::new(),
            },
        ]);
        project.library.parts.push(Published {
            id: DefinitionId(1),
            revision: Revision(1),
            meta: DefinitionMeta {
                name: "RES-0603-10K".into(),
                ..Default::default()
            },
            definition: PartDefinition {
                manufacturer: "Yageo".into(),
                mpn: "RC0603FR-0710KL".into(),
                ..Default::default()
            },
        });

        let mut redactor = ChatLogRedactor::new();
        redactor.add_project(&project);
        redactor.add_path(Path::new(
            "/home/tester/work/SparkBench/sparkbench-main.sparksmith",
        ));

        let raw_chat_log = serde_json::json!({
            "turn_id": 3,
            "items": [
                {
                    "kind": "you",
                    "text": "Inspect SparkBench at /home/tester/work/SparkBench/sparkbench-main.sparksmith and check VBUS_PD, USB_DM, QSPI, OUT_LED_DRV, CAN_BUS."
                },
                {
                    "kind": "reasoning",
                    "text": "Reading /results/beta3/work and checking Yageo RC0603FR-0710KL near VBUS_PD."
                },
                {
                    "kind": "call",
                    "line": "query layout.pads",
                    "state": "done",
                    "input": "{\"net\":\"USB_DM\"}",
                    "reply": "{\"file\":\"/results/beta3/work/sparkbench-main.sparksmith\",\"nets\":[\"VBUS_PD\",\"USB_DM\",\"QSPI\",\"OUT_LED_DRV\",\"CAN_BUS\"],\"mfr\":\"Yageo\",\"mpn\":\"RC0603FR-0710KL\"}"
                },
                {
                    "kind": "reply",
                    "text": "Found RC0603FR-0710KL (Yageo) tied to OUT_LED_DRV and CAN_BUS on SparkBench."
                }
            ]
        });

        let redacted_chat_log = redactor.redact_json(&raw_chat_log);

        let mut modal = FeedbackModal::default();
        let mut ctx = sample_context(FeedbackEntryPoint::AiChatTurn, false);
        ctx.chat_log_json = Some(redacted_chat_log.clone());
        modal.open(ctx);
        modal.include_chat_log = true;
        modal.title = "Routing stall near power rail".into();
        modal.description = "Autoroute stopped early.".into();

        let zip_bytes = modal.build_local_zip_bytes()?;
        let zip_lower = String::from_utf8_lossy(&zip_bytes).to_ascii_lowercase();
        let log_lower = redacted_chat_log.to_ascii_lowercase();

        for leaked in [
            "/home/tester/work/sparkbench/sparkbench-main.sparksmith",
            "/home/tester",
            "/results/beta3/work",
            "sparkbench",
            "vbus_pd",
            "usb_dm",
            "qspi",
            "out_led_drv",
            "can_bus",
            "yageo",
            "rc0603fr-0710kl",
        ] {
            assert!(
                !log_lower.contains(leaked),
                "chat_log.json leaked '{leaked}':\n{redacted_chat_log}"
            );
            assert!(
                !zip_lower.contains(leaked),
                "exported .zip leaked '{leaked}'"
            );
        }
        assert!(zip_lower.contains("chat_log.json"));
        assert!(zip_lower.contains("payload.json"));
        Ok(())
    }
}
