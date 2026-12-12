//! Unified in-app feedback & bug reporting (`POST /v1/feedback/issues`,
//! contract 1.11).
//!
//! Covers both UI/UX / general desktop issues and AI Assistant turn reports,
//! supporting signed-in accounts (linked attribution + higher quotas) as well
//! as rate-limited anonymous submissions (`Auth::WhenSignedIn`).
use crate::hash::base64_decode;
use crate::limits::{
    MAX_FEEDBACK_ACTIONS, MAX_FEEDBACK_CHAT_LOG_BYTES, MAX_FEEDBACK_DESCRIPTION,
    MAX_FEEDBACK_GPU_BACKEND, MAX_FEEDBACK_META_SHORT, MAX_FEEDBACK_PANELS,
    MAX_FEEDBACK_REPRO_BYTES, MAX_FEEDBACK_RUN_ID, MAX_FEEDBACK_SCREENSHOT_B64_BYTES,
    MAX_FEEDBACK_SCREENSHOT_PNG_BYTES, MAX_FEEDBACK_TITLE,
};
use crate::{Error, Result};
#[cfg(feature = "schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// PNG file signature (`89 50 4E 47 0D 0A 1A 0A`).
pub const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// Category of an in-app user feedback / bug report (contract 1.11).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FeedbackCategory {
    #[default]
    UiUx,
    AiAssistant,
    RoutingDrc,
    PartsGenerators,
    BugCrash,
    FeatureRequest,
}

impl FeedbackCategory {
    pub const ALL: [Self; 6] = [
        Self::UiUx,
        Self::AiAssistant,
        Self::RoutingDrc,
        Self::PartsGenerators,
        Self::BugCrash,
        Self::FeatureRequest,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::UiUx => "ui_ux",
            Self::AiAssistant => "ai_assistant",
            Self::RoutingDrc => "routing_drc",
            Self::PartsGenerators => "parts_generators",
            Self::BugCrash => "bug_crash",
            Self::FeatureRequest => "feature_request",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::UiUx => "UI / UX",
            Self::AiAssistant => "AI Assistant",
            Self::RoutingDrc => "Routing / DRC",
            Self::PartsGenerators => "Parts / Generators",
            Self::BugCrash => "Bug / Crash",
            Self::FeatureRequest => "Feature Request",
        }
    }
}

/// Where in the desktop UI the feedback report was initiated (contract 1.11).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FeedbackEntryPoint {
    #[default]
    HelpMenu,
    AiChatTurn,
    AiChatHeader,
    CommandPalette,
    StatusBar,
    Shortcut,
}

impl FeedbackEntryPoint {
    pub const ALL: [Self; 6] = [
        Self::HelpMenu,
        Self::AiChatTurn,
        Self::AiChatHeader,
        Self::CommandPalette,
        Self::StatusBar,
        Self::Shortcut,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::HelpMenu => "help_menu",
            Self::AiChatTurn => "ai_chat_turn",
            Self::AiChatHeader => "ai_chat_header",
            Self::CommandPalette => "command_palette",
            Self::StatusBar => "status_bar",
            Self::Shortcut => "shortcut",
        }
    }
}

/// `POST /v1/feedback/issues` request body (contract 1.11).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct CreateFeedbackIssueRequest {
    pub category: FeedbackCategory,
    pub entry_point: FeedbackEntryPoint,
    pub title: String,
    pub description: String,
    pub app_version: String,
    pub git_sha: String,
    pub os: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_backend: Option<String>,
    pub workspace: String,
    #[serde(default)]
    pub open_panels: Vec<String>,
    #[serde(default)]
    pub recent_actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_privacy_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_log_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_png_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repro_bundle_json: Option<String>,
}

fn check_max_len(field: &str, value: &str, max: usize) -> Result<()> {
    if value.len() > max {
        return Err(Error::TooLarge(format!("{field} exceeds {max} bytes")));
    }
    Ok(())
}

impl CreateFeedbackIssueRequest {
    /// Enforce non-empty title/description, every field & collection bound from
    /// [`crate::limits`], and a valid PNG magic header (`\x89PNG\r\n\x1a\n`)
    /// whenever `screenshot_png_b64` is attached.
    pub fn check(&self) -> Result<()> {
        if self.title.trim().is_empty() {
            return Err(Error::Invalid("feedback title must not be empty".into()));
        }
        check_max_len("feedback title", &self.title, MAX_FEEDBACK_TITLE)?;

        if self.description.trim().is_empty() {
            return Err(Error::Invalid(
                "feedback description must not be empty".into(),
            ));
        }
        check_max_len(
            "feedback description",
            &self.description,
            MAX_FEEDBACK_DESCRIPTION,
        )?;

        check_max_len("app_version", &self.app_version, MAX_FEEDBACK_META_SHORT)?;
        check_max_len("git_sha", &self.git_sha, MAX_FEEDBACK_META_SHORT)?;
        check_max_len("os", &self.os, MAX_FEEDBACK_META_SHORT)?;
        check_max_len("workspace", &self.workspace, MAX_FEEDBACK_META_SHORT)?;

        if let Some(gpu) = &self.gpu_backend {
            check_max_len("gpu_backend", gpu, MAX_FEEDBACK_GPU_BACKEND)?;
        }

        if self.open_panels.len() > MAX_FEEDBACK_PANELS {
            return Err(Error::TooLarge(format!(
                "open_panels exceeds {MAX_FEEDBACK_PANELS} items"
            )));
        }
        for panel in &self.open_panels {
            check_max_len("open_panels item", panel, MAX_FEEDBACK_META_SHORT)?;
        }

        if self.recent_actions.len() > MAX_FEEDBACK_ACTIONS {
            return Err(Error::TooLarge(format!(
                "recent_actions exceeds {MAX_FEEDBACK_ACTIONS} items"
            )));
        }
        for action in &self.recent_actions {
            check_max_len("recent_actions item", action, MAX_FEEDBACK_META_SHORT)?;
        }

        if let Some(run_id) = &self.ai_run_id {
            check_max_len("ai_run_id", run_id, MAX_FEEDBACK_RUN_ID)?;
        }
        if let Some(mode) = &self.ai_privacy_mode {
            check_max_len("ai_privacy_mode", mode, MAX_FEEDBACK_META_SHORT)?;
        }
        if let Some(chat_log) = &self.chat_log_json {
            check_max_len("chat_log_json", chat_log, MAX_FEEDBACK_CHAT_LOG_BYTES)?;
        }
        if let Some(repro) = &self.repro_bundle_json {
            check_max_len("repro_bundle_json", repro, MAX_FEEDBACK_REPRO_BYTES)?;
        }
        if let Some(shot_b64) = &self.screenshot_png_b64 {
            check_max_len(
                "screenshot_png_b64",
                shot_b64,
                MAX_FEEDBACK_SCREENSHOT_B64_BYTES,
            )?;
            let decoded = base64_decode(shot_b64).ok_or_else(|| {
                Error::Invalid("screenshot_png_b64 is not valid standard base64".into())
            })?;
            if decoded.len() > MAX_FEEDBACK_SCREENSHOT_PNG_BYTES {
                return Err(Error::TooLarge(format!(
                    "decoded screenshot exceeds {MAX_FEEDBACK_SCREENSHOT_PNG_BYTES} bytes"
                )));
            }
            if !decoded.starts_with(PNG_MAGIC) {
                return Err(Error::Invalid(
                    "screenshot_png_b64 must decode to a valid PNG image".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Receipt returned by `POST /v1/feedback/issues` (contract 1.11).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(JsonSchema))]
pub struct FeedbackIssueReceipt {
    pub id: String,
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub anonymous: bool,
}
