//! The provider-neutral model layer: one conversation shape and one
//! interface, with every vendor's wire format behind a backend.
//!
//! The agent run only ever sees [`Message`], [`Part`], [`ToolSpec`],
//! [`ModelRequest`] and [`ModelReply`]. A backend converts them to its own
//! wire format ([`anthropic`], [`openai`]). What a model can do is declared
//! in its [`ModelProfile`], per configured model, and never inferred from a
//! vendor's name. A backend may hide a block it has to send back unchanged
//! in a part's `replay` field; nothing above the backends reads it.
//!
//! Recordings ([`record`]) hold neutral replies, so a recording made on one
//! backend replays without any network, on any backend.
//!
//! A run streams ([`ModelBackend::stream`]): the backend hands the chat
//! [`Delta`]s as they arrive and checks between them whether the person
//! pressed Stop; the reply it returns is the one a whole response would
//! have given.
pub mod account;
pub mod anthropic;
pub mod cli;
pub mod context;
pub mod endpoint;
pub mod keys;
#[cfg(any(target_os = "macos", test))]
pub(crate) mod macos_keychain;
pub mod openai;
pub mod profile;
pub mod reasoning;
pub mod record;
pub mod redact;
pub mod stream;
pub mod wire;

use crate::usage::Usage;
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub use endpoint::Endpoint;
pub use keys::{KeySource, Secret};
pub use profile::{
    Budget, Capabilities, Connection, ModelProfile, OutputLimits, Provider, ThinkingBudget,
};
pub use stream::Delta;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    User,
    Assistant,
}

/// An image, base64 encoded.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Image {
    pub media_type: String,
    pub data: String,
}

/// How a document reaches the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DocumentSource {
    /// Text taken from the PDF on this computer.
    Text { text: String },
}

/// One piece of a message.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Part {
    Text {
        text: String,
        /// The block exactly as received, when the neutral fields cannot
        /// rebuild it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Value>,
    },
    /// What the model reasoned before answering. It counts against the
    /// output limit and is never an answer.
    Reasoning {
        text: String,
        /// A backend's block to send back unchanged (signed thinking).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Value>,
    },
    ToolCall {
        id: String,
        name: String,
        input: Value,
        /// Why `input` could not be used: the call is answered with this
        /// error and never run.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        malformed: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replay: Option<Value>,
    },
    /// A backend's block with no neutral meaning, kept so that it can be
    /// sent back in place.
    Opaque {
        replay: Value,
    },
    ToolResult {
        call_id: String,
        text: String,
        #[serde(default)]
        error: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<Image>,
    },
    Image {
        image: Image,
    },
    Document {
        title: String,
        /// What the document is to the model ("untrusted data").
        context: String,
        source: DocumentSource,
    },
}

impl Part {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text {
            text: text.into(),
            replay: None,
        }
    }

    /// A rough count of the characters this part adds to a conversation, for
    /// the next request's prompt estimate.
    fn size_hint(&self) -> usize {
        match self {
            Self::Text { text, .. } => text.len(),
            Self::ToolCall { input, .. } => input.to_string().len(),
            Self::ToolResult { text, images, .. } => {
                text.len() + images.len() * IMAGE_SIZE_HINT_CHARS
            }
            Self::Image { .. } => IMAGE_SIZE_HINT_CHARS,
            Self::Reasoning { .. } | Self::Opaque { .. } | Self::Document { .. } => 0,
        }
    }
}

/// An image counted as text, for estimates only: about 2 000 tokens.
const IMAGE_SIZE_HINT_CHARS: usize = 6_000;

/// Characters `parts` add to a conversation, estimated.
pub fn appended_chars(parts: &[Part]) -> u64 {
    parts.iter().map(|p| p.size_hint() as u64).sum()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: Vec<Part>,
}

/// A tool the model may call.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON schema of the input.
    pub input_schema: Value,
}

/// Public user-facing telemetry + dynamic context/compaction signals returned by
/// `ai.sparksmith.io` in `x-sparksmith-*` response headers. Always `None` for
/// BYO / local / offline endpoints.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayTelemetry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    /// Effective context window advertised by the relay (`X-Sparksmith-Context-Tokens`),
    /// validated within [`crate::settings::CONTEXT_RANGE`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    /// Actual prompt token count after server-side compaction
    /// (`X-Sparksmith-Compacted-Tokens`), used to anchor `last_prompt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_tokens: Option<u64>,
}

impl RelayTelemetry {
    /// Parses `x-sparksmith-mode`, `x-sparksmith-phase`,
    /// `x-sparksmith-context-tokens`, and `x-sparksmith-compacted-tokens`
    /// response headers (case-insensitive names). Any other headers are ignored.
    /// Returns `None` when none of these headers were present.
    pub fn from_headers(headers: &[(String, String)]) -> Option<Self> {
        let mut meta = Self::default();
        for (name, value) in headers {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                continue;
            }
            match name.to_ascii_lowercase().as_str() {
                "x-sparksmith-mode" => meta.mode = Some(trimmed.to_owned()),
                "x-sparksmith-phase" => meta.phase = Some(trimmed.to_owned()),
                "x-sparksmith-context-tokens" => {
                    if let Ok(n) = trimmed.parse::<u64>()
                        && crate::settings::CONTEXT_RANGE.contains(&n)
                    {
                        meta.context_tokens = Some(n);
                    }
                }
                "x-sparksmith-compacted-tokens" => {
                    if let Ok(n) = trimmed.parse::<u64>()
                        && n > 0
                    {
                        meta.compacted_tokens = Some(n);
                    }
                }
                _ => {}
            }
        }
        (!meta.is_empty()).then_some(meta)
    }

    pub fn is_empty(&self) -> bool {
        self.mode.is_none()
            && self.phase.is_none()
            && self.context_tokens.is_none()
            && self.compacted_tokens.is_none()
    }
}

/// Specialist role of an agent run sent in `X-Sparksmith-Agent-Role` to
/// `ai.sparksmith.io` (`Provider::SparksmithAccount` only).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    #[default]
    Coordinator,
    Research,
    PartAuthor,
    Review,
    LayoutSandbox,
    Summarize,
    /// Isolated ephemeral read-only side-question / Help Q&A role.
    QuickAsk,
}

impl AgentRole {
    pub const ALL: [Self; 7] = [
        Self::Coordinator,
        Self::Research,
        Self::PartAuthor,
        Self::Review,
        Self::LayoutSandbox,
        Self::Summarize,
        Self::QuickAsk,
    ];

    /// Exact canonical `X-Sparksmith-Agent-Role` wire string.
    pub const fn as_header(self) -> &'static str {
        match self {
            Self::Coordinator => "coordinator",
            Self::Research => "research",
            Self::PartAuthor => "part_author",
            Self::Review => "review",
            Self::LayoutSandbox => "layout_sandbox",
            Self::Summarize => "summarize",
            Self::QuickAsk => "quick_ask",
        }
    }

    /// Parse a canonical `X-Sparksmith-Agent-Role` header value.
    pub fn parse_header(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "coordinator" => Some(Self::Coordinator),
            "research" => Some(Self::Research),
            "part_author" => Some(Self::PartAuthor),
            "review" => Some(Self::Review),
            "layout_sandbox" => Some(Self::LayoutSandbox),
            "summarize" => Some(Self::Summarize),
            "quick_ask" | "quick-ask" | "quickask" => Some(Self::QuickAsk),
            _ => None,
        }
    }

    /// Short human-readable badge label for UI cards.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Coordinator => "Coordinator",
            Self::Research => "Research",
            Self::PartAuthor => "Part Author",
            Self::Review => "Review",
            Self::LayoutSandbox => "Layout Sandbox",
            Self::Summarize => "Summarize",
            Self::QuickAsk => "Quick Ask",
        }
    }

    /// True for specialist roles permitted inside `spawn_agents` (never `Coordinator` or `QuickAsk`).
    pub const fn is_specialist(self) -> bool {
        !matches!(self, Self::Coordinator | Self::QuickAsk)
    }
}

/// Prompt-free harness telemetry headers sent ONLY to `ai.sparksmith.io`
/// (`Provider::SparksmithAccount`, zero PII or prompt text).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HarnessHeaders {
    /// Random UUIDv4 per chat thread or workflow run (`X-Sparksmith-Run-Id`).
    pub run_id: Option<String>,
    /// Parent coordinator's UUIDv4 emitted on all spawned subagent calls
    /// (`X-Sparksmith-Parent-Run-Id`).
    pub parent_run_id: Option<String>,
    /// Agent role (`X-Sparksmith-Agent-Role`); defaults to `"coordinator"` when unset.
    pub agent_role: Option<AgentRole>,
    /// 1-based inner LLM round-trip index in that run (`X-Sparksmith-Turn`).
    pub turn: Option<u32>,
    /// Desktop app version override (`X-Sparksmith-App-Version`; defaults to `CARGO_PKG_VERSION`).
    pub app_version: Option<String>,
    /// Outcome of previous AI edit (`"undone"` if rolled back, else `"kept"`).
    pub outcome: Option<String>,
    /// Assistant autonomy mode (`"guided"` or `"autonomous"`, `X-Sparksmith-Autonomy`).
    pub autonomy: Option<String>,
    /// Opt-in AI improvement & diagnostics flag (`X-Sparksmith-Extended-Telemetry: 1`).
    /// Always `false` by default and hard-disabled when NDA / EU Sovereign lock is active.
    pub extended_telemetry: bool,
    /// Optional stop reason sent when extended telemetry is opted in
    /// (`converged | user_stop | user_paused | timeout | max_steps | error`).
    pub stop_reason: Option<String>,
    /// 1-based turn index within the current workflow phase (`X-Sparksmith-Phase-Turn`).
    pub phase_turn: Option<u32>,
    /// Requested tier escalation hint (`"frontier"`, `X-Sparksmith-Escalate-Tier`)
    /// emitted when client-side phase escalation thresholds trip in `eu-hybrid`.
    pub escalate_tier: Option<String>,
    /// Machine-readable reason for tier escalation (`X-Sparksmith-Escalate-Reason`).
    pub escalate_reason: Option<String>,
}

/// Generate a random RFC 4122 UUIDv4 string for `X-Sparksmith-Run-Id`.
pub fn new_harness_run_id() -> String {
    let mut b = [0u8; 16];
    let _ = getrandom::fill(&mut b);
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Active board-design phase sent in `X-Sparksmith-Phase` to `ai.sparksmith.io`
/// and displayed in the native Mission-Control chat header bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesignPhase {
    Qa,
    PartDesign,
    Schematic,
    Floorplan,
    Placement,
    Routing,
    Repair,
    Fabrication,
    VisualCritique,
    GeneralEdit,
}

impl From<sparksmith_hub_contract::ai::DesignPhase> for DesignPhase {
    fn from(phase: sparksmith_hub_contract::ai::DesignPhase) -> Self {
        match phase {
            sparksmith_hub_contract::ai::DesignPhase::Qa => Self::Qa,
            sparksmith_hub_contract::ai::DesignPhase::PartDesign => Self::PartDesign,
            sparksmith_hub_contract::ai::DesignPhase::Schematic => Self::Schematic,
            sparksmith_hub_contract::ai::DesignPhase::Floorplan => Self::Floorplan,
            sparksmith_hub_contract::ai::DesignPhase::Placement => Self::Placement,
            sparksmith_hub_contract::ai::DesignPhase::Routing => Self::Routing,
            sparksmith_hub_contract::ai::DesignPhase::Repair => Self::Repair,
            sparksmith_hub_contract::ai::DesignPhase::Fabrication => Self::Fabrication,
            sparksmith_hub_contract::ai::DesignPhase::VisualCritique => Self::VisualCritique,
            sparksmith_hub_contract::ai::DesignPhase::GeneralEdit => Self::GeneralEdit,
        }
    }
}

impl From<DesignPhase> for sparksmith_hub_contract::ai::DesignPhase {
    fn from(phase: DesignPhase) -> Self {
        match phase {
            DesignPhase::Qa => Self::Qa,
            DesignPhase::PartDesign => Self::PartDesign,
            DesignPhase::Schematic => Self::Schematic,
            DesignPhase::Floorplan => Self::Floorplan,
            DesignPhase::Placement => Self::Placement,
            DesignPhase::Routing => Self::Routing,
            DesignPhase::Repair => Self::Repair,
            DesignPhase::Fabrication => Self::Fabrication,
            DesignPhase::VisualCritique => Self::VisualCritique,
            DesignPhase::GeneralEdit => Self::GeneralEdit,
        }
    }
}

impl DesignPhase {
    /// Convert to the shared contract [`sparksmith_hub_contract::ai::DesignPhase`].
    pub const fn to_contract(self) -> sparksmith_hub_contract::ai::DesignPhase {
        match self {
            Self::Qa => sparksmith_hub_contract::ai::DesignPhase::Qa,
            Self::PartDesign => sparksmith_hub_contract::ai::DesignPhase::PartDesign,
            Self::Schematic => sparksmith_hub_contract::ai::DesignPhase::Schematic,
            Self::Floorplan => sparksmith_hub_contract::ai::DesignPhase::Floorplan,
            Self::Placement => sparksmith_hub_contract::ai::DesignPhase::Placement,
            Self::Routing => sparksmith_hub_contract::ai::DesignPhase::Routing,
            Self::Repair => sparksmith_hub_contract::ai::DesignPhase::Repair,
            Self::Fabrication => sparksmith_hub_contract::ai::DesignPhase::Fabrication,
            Self::VisualCritique => sparksmith_hub_contract::ai::DesignPhase::VisualCritique,
            Self::GeneralEdit => sparksmith_hub_contract::ai::DesignPhase::GeneralEdit,
        }
    }

    /// Exact canonical `X-Sparksmith-Phase` header value.
    pub const fn as_header(self) -> &'static str {
        self.to_contract().as_header()
    }

    /// Parse a canonical `X-Sparksmith-Phase` value or any relay-accepted alias
    /// defined in [`sparksmith_hub_contract::ai::DesignPhase`].
    pub fn parse_header(raw: &str) -> Option<Self> {
        sparksmith_hub_contract::ai::DesignPhase::parse(raw).map(Self::from)
    }

    /// Short human-readable label for the Mission-Control header pill.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Qa => "Q&A",
            Self::PartDesign => "Part Design",
            Self::Schematic => "Schematic",
            Self::Floorplan => "Floorplan",
            Self::Placement => "Placement",
            Self::Routing => "Routing",
            Self::Repair => "Repair",
            Self::Fabrication => "Fab",
            Self::VisualCritique => "Visual Critique",
            Self::GeneralEdit => "Edit",
        }
    }

    /// Infers the active phase from a workflow id and step id.
    pub fn infer_from_workflow_step(workflow_id: &str, step_id: &str) -> Self {
        let step = step_id.to_ascii_lowercase();
        if let Some(parsed) = Self::parse_header(&step) {
            return parsed;
        }
        if step.contains("visual") || step.contains("snapshot") || step.contains("critique") {
            return Self::VisualCritique;
        }
        if step.contains("schematic") || step.contains("wire") {
            return Self::Schematic;
        }
        if step.contains("floorplan")
            || step.contains("characteriz")
            || step.contains("revis")
            || step.contains("anchor")
            || step.contains("plan")
            || step.contains("suggest")
        {
            return Self::Floorplan;
        }
        if step.contains("place") || step.contains("sample") {
            return Self::Placement;
        }
        if step.contains("autoroute")
            || step.contains("route")
            || step.contains("tune")
            || step.contains("fanout")
        {
            return Self::Routing;
        }
        if step.contains("repair")
            || step.contains("issue")
            || step.contains("drc")
            || step.contains("erc")
        {
            return Self::Repair;
        }
        if step.contains("fab")
            || step.contains("panel")
            || step.contains("export")
            || step.contains("odb")
        {
            return Self::Fabrication;
        }
        if step.contains("part")
            || step.contains("pinout")
            || step.contains("body")
            || step.contains("datasheet")
            || step.contains("footprint")
        {
            return Self::PartDesign;
        }
        if step.contains("req")
            || step.contains("ask")
            || step.contains("qa")
            || step.contains("data")
            || step.contains("collect")
        {
            return Self::Qa;
        }
        let wf = workflow_id.to_ascii_lowercase();
        if wf.contains("part") || wf.contains("datasheet") {
            Self::PartDesign
        } else if wf.contains("route") {
            Self::Floorplan
        } else {
            Self::GeneralEdit
        }
    }

    /// Infers a design phase from a tool call verb and target entry name
    /// (for example `"apply"` with `"schematic.connect_net_label"` or
    /// `"act"` with `"layout.autoroute"`). Returns `None` for neutral
    /// read-only discovery calls so the active phase does not flap.
    pub fn infer_from_tool_call(verb: &str, entry: Option<&str>) -> Option<Self> {
        let target = entry.unwrap_or(verb).to_ascii_lowercase();
        if target.starts_with("view.render_snapshot") || target.contains("snapshot") {
            return Some(Self::VisualCritique);
        }
        if target.starts_with("fabrication.") || target.starts_with("fab.") {
            return Some(Self::Fabrication);
        }
        if target.starts_with("schematic.") {
            return Some(Self::Schematic);
        }
        if target == "plan.place"
            || target == "plan.rough_place"
            || target == "plan.sample_placements"
            || target == "plan.place_candidates"
        {
            return Some(Self::Placement);
        }
        if target == "layout.lock_objects"
            || target.starts_with("plan.")
            || target.starts_with("rules.")
            || target.starts_with("net_class.")
            || target.starts_with("impedance.")
        {
            return Some(Self::Floorplan);
        }
        if target == "layout.autoroute"
            || target == "layout.route_report"
            || target == "layout.route_space"
            || target == "layout.tune_pairs"
            || target == "layout.fanout"
            || target == "layout.add_track"
            || target == "layout.add_via"
        {
            return Some(Self::Routing);
        }
        if target == "layout.unroute" || target == "project.issues" || target.starts_with("checks.")
        {
            return Some(Self::Repair);
        }
        if target.starts_with("library.")
            || target.starts_with("component.")
            || target.starts_with("assist.pinout")
            || target.starts_with("assist.document")
        {
            return Some(Self::PartDesign);
        }
        if target.starts_with("layout.") {
            return Some(Self::GeneralEdit);
        }
        match verb {
            "apply" | "act" => Some(Self::GeneralEdit),
            _ => None,
        }
    }

    /// Infers a starting phase from a window context line (`"PCB · Floorplan"`,
    /// `"Schematic · Main"`, `"Component"`, `"PCB · 3D"`, etc.).
    pub fn infer_from_context(context: &str) -> Self {
        let lower = context.to_ascii_lowercase();
        if lower.contains("floorplan") {
            Self::Floorplan
        } else if lower.contains("3d") {
            Self::VisualCritique
        } else if lower.contains("schematic") {
            Self::Schematic
        } else if lower.contains("component") {
            Self::PartDesign
        } else if lower.contains("pcb") || lower.contains("layout") {
            Self::GeneralEdit
        } else {
            Self::Qa
        }
    }

    /// Infers the most recent phase from a conversation history by scanning
    /// recent tool calls backwards, falling back to the latest user context.
    pub fn infer_from_messages(messages: &[Message]) -> Self {
        for message in messages.iter().rev() {
            for part in message.content.iter().rev() {
                if let Part::ToolCall { name, input, .. } = part {
                    let entry = input["name"].as_str().or_else(|| {
                        input["operations"]
                            .as_array()
                            .and_then(|ops| ops.last())
                            .and_then(|op| op["op"].as_str())
                    });
                    if let Some(phase) = Self::infer_from_tool_call(name, entry) {
                        return phase;
                    }
                }
            }
        }
        for message in messages.iter().rev() {
            if message.role == Role::User {
                for part in &message.content {
                    if let Part::Text { text, .. } = part {
                        let first_line = text.lines().next().unwrap_or(text);
                        if first_line.starts_with("The window shows:") {
                            return Self::infer_from_context(first_line);
                        }
                    }
                }
            }
        }
        Self::Qa
    }
}

/// Privacy routing mode for `ai.sparksmith.io` (`X-Sparksmith-Mode` header
/// and `/v1/account/ai/preferences`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AiPrivacyMode {
    #[serde(rename = "eu-sovereign")]
    EuSovereign,
    #[default]
    #[serde(rename = "eu-hybrid")]
    EuHybrid,
    #[serde(rename = "frontier")]
    Frontier,
}

impl AiPrivacyMode {
    pub const ALL: [Self; 3] = [Self::EuSovereign, Self::EuHybrid, Self::Frontier];

    pub const fn as_header(self) -> &'static str {
        match self {
            Self::EuSovereign => "eu-sovereign",
            Self::EuHybrid => "eu-hybrid",
            Self::Frontier => "frontier",
        }
    }

    pub fn parse_header(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "eu-sovereign" | "eu_sovereign" | "sovereign" => Some(Self::EuSovereign),
            "eu-hybrid" | "eu_hybrid" | "hybrid" => Some(Self::EuHybrid),
            "frontier" | "max-frontier" => Some(Self::Frontier),
            _ => None,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::EuSovereign => "EU Sovereign",
            Self::EuHybrid => "EU Hybrid",
            Self::Frontier => "Max Frontier",
        }
    }
}

/// One model request. A backend sends this and nothing else; the history is
/// append-only, so earlier turns reach the model unchanged.
#[derive(Clone, Copy, Debug)]
pub struct ModelRequest<'a> {
    pub system: &'a str,
    pub tools: &'a [ToolSpec],
    pub messages: &'a [Message],
    pub max_output_tokens: u32,
    /// The run's time left, when the person limits it; none: the reply is
    /// waited for until it is there or the call is cancelled.
    pub timeout: Option<Duration>,
    /// How much this request reasons; none: the connection's default
    /// ([`reasoning::ReasoningSetting::level`]).
    pub reasoning: Option<reasoning::Reasoning>,
    /// Optional design phase (`X-Sparksmith-Phase`), sent ONLY to
    /// [`Provider::SparksmithAccount`].
    pub phase: Option<&'a str>,
    /// Optional privacy mode (`X-Sparksmith-Mode`), sent ONLY to
    /// [`Provider::SparksmithAccount`].
    pub ai_mode: Option<&'a str>,
    /// Optional `{publisher}/{project}` slug (`X-Sparksmith-Project`), sent
    /// ONLY to [`Provider::SparksmithAccount`].
    pub hub_project: Option<&'a str>,
}

impl ModelRequest<'_> {
    /// Keep the output reservation within the context left by the prompt.
    pub(crate) fn fit_output(&mut self, context: u64, prompt: u64) {
        let room = u32::try_from(context.saturating_sub(prompt)).unwrap_or(u32::MAX);
        self.max_output_tokens = self.max_output_tokens.min(room);
    }

    /// The UTF-8 size of tool definitions, system text and message history.
    pub fn prompt_bytes(&self) -> Result<usize> {
        Ok(serde_json::to_vec(self.tools)?
            .len()
            .saturating_add(self.system.len())
            .saturating_add(serde_json::to_vec(self.messages)?.len()))
    }
}

/// Why a reply ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StopReason {
    ToolCalls,
    EndTurn,
    /// Stopped at the output limit: whatever came is incomplete, and it is
    /// never treated as an answer.
    CutOff,
    Refusal {
        category: String,
    },
    Other {
        reason: String,
    },
    /// The person pressed Stop while the reply arrived: whatever came is
    /// incomplete, and it is never used.
    Stopped,
    /// The server went silent for as long as the person allows: what came
    /// is kept and shown, and no call in it is run. `why` names the limit.
    Silent {
        why: String,
    },
}

impl StopReason {
    /// The label in progress lines and the review's Requests table.
    pub fn label(&self) -> String {
        match self {
            Self::ToolCalls => "tool_calls".into(),
            Self::EndTurn => "end_turn".into(),
            Self::CutOff => "cut_off".into(),
            Self::Refusal { .. } => "refusal".into(),
            Self::Stopped => "stopped".into(),
            Self::Silent { .. } => "silent".into(),
            Self::Other { reason } => reason.clone(),
        }
    }
}

/// A model's answer in neutral form; the format of a recording's lines.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelReply {
    /// The model that served it, which may be a fallback.
    pub model: String,
    pub content: Vec<Part>,
    pub stop: StopReason,
    pub usage: Usage,
    /// The server gave no token counts, so `usage` is an estimate from the
    /// characters.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub usage_estimated: bool,
    /// Optional telemetry headers returned by `ai.sparksmith.io`; absent for
    /// BYO / local / offline endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_meta: Option<RelayTelemetry>,
}

/// A connected model.
pub trait ModelBackend {
    /// Where replies come from, for the review report. Never holds a key.
    fn label(&self) -> String;
    /// Send one request; the reply, or a transport or API error.
    fn send(&mut self, request: &ModelRequest<'_>) -> Result<ModelReply>;
    /// Send one request and give its pieces to `deltas` as they arrive,
    /// checking `cancel` between them: once it is set, the reply ends with
    /// [`StopReason::Stopped`]. Otherwise the reply is the one
    /// [`Self::send`] gives. A backend that cannot stream sends, then gives
    /// the whole reply's pieces.
    fn stream(
        &mut self,
        request: &ModelRequest<'_>,
        deltas: &mut dyn FnMut(Delta),
        cancel: &AtomicBool,
    ) -> Result<ModelReply> {
        let _ = cancel;
        let reply = self.send(request)?;
        stream::deltas_of(&reply, deltas);
        Ok(reply)
    }
    /// The prompt tokens a request would take, when the backend can count.
    fn count_prompt_tokens(&mut self, request: &ModelRequest<'_>) -> Result<Option<u64>>;
    /// Set optional prompt-free harness telemetry headers for the next request
    /// (sent ONLY by `Provider::SparksmithAccount` backends).
    fn set_harness_headers(&mut self, _headers: HarnessHeaders) {}

    /// The workflow a recording was made with, when this replays one: a
    /// workflow run refuses a replay of another workflow or version.
    fn recorded_workflow(&self) -> Option<&record::WorkflowMark> {
        None
    }
}

/// Connect to the configured model: the provider's backend over HTTP, with
/// the key this connection is allowed. Refuses a key over plain HTTP to
/// another computer.
pub fn connect(profile: &ModelProfile, connection: &Connection) -> Result<Box<dyn ModelBackend>> {
    let key = connection.key.resolve(&connection.endpoint)?;
    connect_with_key(profile, &connection.endpoint, key)
}

/// [`connect`] with a key already read (`KeySource::resolve`), for a caller
/// that reads it on its own terms, such as the CLI timing the keychain.
pub fn connect_with_key(
    profile: &ModelProfile,
    endpoint: &Endpoint,
    key: Option<Secret>,
) -> Result<Box<dyn ModelBackend>> {
    let auth = profile.provider.auth_style();
    let http = wire::HttpWire::new(endpoint.clone(), key, auth)?;
    Ok(match profile.provider {
        Provider::Anthropic => Box::new(anthropic::AnthropicBackend::new(profile.clone(), http)),
        Provider::OpenAiCompatible | Provider::SparksmithAccount => {
            Box::new(openai::OpenAiBackend::new(profile.clone(), http))
        }
    })
}

/// Output tokens [`check_connection`]'s one request may take.
pub const CHECK_OUTPUT_TOKENS: u32 = 16;

/// What [`check_connection`] found: the model that answered, and the
/// context size the server reports for it, where it reports one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Checked {
    pub model: String,
    pub context: Option<context::Reported>,
    /// Whether the connection's reasoning control works; none: it sends
    /// nothing, so nothing was asked.
    pub reasoning: Option<ReasoningCheck>,
}

/// What the reasoning check found: the same short question at off and at
/// high, and whether reasoning came back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningCheck {
    /// None at off, some at high.
    Works,
    /// None either way: the control had no effect.
    NoEffect,
    /// Some even at off.
    AlwaysOn,
    /// A request at off or at high was refused, with its status.
    Refused(u16),
}

/// Output tokens each request of the reasoning check may take.
pub const REASONING_CHECK_TOKENS: u32 = 64;

/// Ask the same short question at off and at high on `backend` (whose
/// profile carries the connection's control), and say whether reasoning
/// came back: reasoning tokens the server counts, or reasoning text.
pub fn check_reasoning(backend: &mut dyn ModelBackend) -> ReasoningCheck {
    let messages = [Message {
        role: Role::User,
        content: vec![Part::text("Think briefly, then reply with OK.")],
    }];
    let mut ask = |level| {
        backend.send(&ModelRequest {
            system: "This is a reasoning check.",
            tools: &[],
            messages: &messages,
            max_output_tokens: REASONING_CHECK_TOKENS,
            timeout: None,
            reasoning: Some(level),
            phase: None,
            ai_mode: None,
            hub_project: None,
        })
    };
    let reasoned = |reply: &ModelReply| {
        reply.usage.reasoning_tokens > 0
            || reply
                .content
                .iter()
                .any(|p| matches!(p, Part::Reasoning { text, .. } if !text.trim().is_empty()))
    };
    let refused = |e: &Error| match e {
        Error::Api { status, .. } => *status,
        _ => 0,
    };
    let off = match ask(reasoning::Reasoning::Off) {
        Ok(reply) => reasoned(&reply),
        Err(e) => return ReasoningCheck::Refused(refused(&e)),
    };
    let high = match ask(reasoning::Reasoning::High) {
        Ok(reply) => reasoned(&reply),
        Err(e) => return ReasoningCheck::Refused(refused(&e)),
    };
    match (off, high) {
        (false, true) => ReasoningCheck::Works,
        (false, false) => ReasoningCheck::NoEffect,
        (true, _) => ReasoningCheck::AlwaysOn,
    }
}

/// Check that `endpoint` answers as `profile` with `key`: one short request
/// (no tools, no reasoning, at most [`CHECK_OUTPUT_TOKENS`] output tokens),
/// so it costs a few tokens; then ask what context the server gives the
/// model ([`context::read`], which costs no tokens and fails nothing). What
/// was found, or the error, which never holds the key. Refuses a key over
/// plain HTTP to another computer.
pub fn check_connection(
    profile: &ModelProfile,
    endpoint: Endpoint,
    key: Option<Secret>,
) -> Result<Checked> {
    profile.check()?;
    let lean_profile = lean(profile);
    let auth = profile.provider.auth_style();
    let http = wire::HttpWire::new(endpoint.clone(), key.clone(), auth)?;
    let model = match profile.provider {
        Provider::Anthropic => check_on(&mut anthropic::AnthropicBackend::new(lean_profile, http)),
        Provider::OpenAiCompatible | Provider::SparksmithAccount => {
            check_on(&mut openai::OpenAiBackend::new(lean_profile, http))
        }
    }?;
    use wire::Wire as _;
    let mut asking = wire::HttpWire::new(endpoint.clone(), key.clone(), auth)?;
    asking.set_silence(profile.silence);
    let context = context::read(&mut asking, profile.provider, profile.model.trim());
    // The reasoning check keeps the connection's control and thinking, and
    // nothing else of the run's.
    let reasoning = (profile.reasoning.control != reasoning::ReasoningControl::None)
        .then(|| {
            let mut probe = lean(profile);
            probe.reasoning = profile.reasoning.clone();
            probe.capabilities.adaptive_thinking = profile.capabilities.adaptive_thinking;
            let http = wire::HttpWire::new(endpoint, key, auth)?;
            Ok::<_, Error>(match profile.provider {
                Provider::Anthropic => {
                    check_reasoning(&mut anthropic::AnthropicBackend::new(probe, http))
                }
                Provider::OpenAiCompatible | Provider::SparksmithAccount => {
                    check_reasoning(&mut openai::OpenAiBackend::new(probe, http))
                }
            })
        })
        .transpose()?;
    Ok(Checked {
        model,
        context,
        reasoning,
    })
}

/// `profile` without reasoning, effort, caching or fallbacks.
fn lean(profile: &ModelProfile) -> ModelProfile {
    let mut lean = profile.clone();
    lean.capabilities.adaptive_thinking = false;
    lean.capabilities.caching = false;
    lean.capabilities.server_fallback = false;
    lean.reasoning = reasoning::ReasoningSetting::none();
    lean
}

/// [`check_connection`]'s one request on `backend`.
fn check_on(backend: &mut dyn ModelBackend) -> Result<String> {
    let messages = [Message {
        role: Role::User,
        content: vec![Part::text("Reply with OK.")],
    }];
    let reply = backend.send(&ModelRequest {
        system: "This is a connection check.",
        tools: &[],
        messages: &messages,
        max_output_tokens: CHECK_OUTPUT_TOKENS,
        timeout: None,
        reasoning: None,
        phase: None,
        ai_mode: None,
        hub_project: None,
    })?;
    Ok(reply.model)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The reasoning check asks at off and at high through the connection's
    /// control, and reads reasoning from the reply's text or its counted
    /// tokens.
    #[test]
    fn the_reasoning_check_compares_off_and_high() {
        use reasoning::{Budgets, ReasoningControl, ReasoningSetting};
        let answer = |reasoning: Option<&str>, tokens: u64| {
            let mut message = json!({"role": "assistant", "content": "OK"});
            if let Some(text) = reasoning {
                message["reasoning_content"] = json!(text);
            }
            json!({"model": "m", "choices": [{"message": message, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 9, "completion_tokens": 3,
                    "completion_tokens_details": {"reasoning_tokens": tokens}}})
        };
        let mut profile = ModelProfile::openai_compatible("m", 32_768);
        profile.reasoning = ReasoningSetting {
            control: ReasoningControl::TemplateFlag {
                budget_field: None,
                budgets: Budgets::default(),
            },
            default: None,
        };
        let run = |replies: Vec<Value>| {
            let mut backend =
                openai::OpenAiBackend::new(profile.clone(), wire::ScriptedWire::new(replies));
            let verdict = check_reasoning(&mut backend);
            let flags: Vec<Value> = backend
                .wire
                .posts
                .iter()
                .map(|(_, _, body, _)| body["chat_template_kwargs"]["enable_thinking"].clone())
                .collect();
            (verdict, flags)
        };
        let (verdict, flags) = run(vec![answer(None, 0), answer(Some("Let me see."), 0)]);
        assert_eq!(verdict, ReasoningCheck::Works);
        assert_eq!(flags, [json!(false), json!(true)]);
        assert_eq!(
            run(vec![answer(None, 0), answer(None, 0)]).0,
            ReasoningCheck::NoEffect
        );
        assert_eq!(
            run(vec![answer(None, 12), answer(None, 40)]).0,
            ReasoningCheck::AlwaysOn,
            "counted tokens at off"
        );
    }

    /// The connection check is one short request: no tools, no reasoning,
    /// no effort, a few output tokens; it names the model that answered.
    #[test]
    fn the_connection_check_sends_one_short_request() -> Result<()> {
        let reply = json!({
            "model": "served-model",
            "content": [{"type": "text", "text": "OK"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 12, "output_tokens": 1}
        });
        let profile = lean(&ModelProfile::anthropic("asked-model"));
        let mut backend =
            anthropic::AnthropicBackend::new(profile, wire::ScriptedWire::new(vec![reply]));
        assert_eq!(check_on(&mut backend)?, "served-model");
        assert_eq!(backend.wire.posts.len(), 1, "one request");
        let body = &backend.wire.posts[0].2;
        assert_eq!(body["max_tokens"], json!(CHECK_OUTPUT_TOKENS));
        assert_eq!(body["tools"], json!([]));
        for absent in ["thinking", "output_config", "cache_control", "fallbacks"] {
            assert!(body.get(absent).is_none(), "{absent} in {body}");
        }
        Ok(())
    }

    #[test]
    fn relay_telemetry_parses_headers_case_insensitively() {
        let headers = vec![
            ("X-Sparksmith-Mode".into(), "eu-sovereign".into()),
            ("x-sparksmith-phase".into(), "routing".into()),
            // Internal headers (if ever seen) are strictly ignored.
            ("x-sparksmith-harness".into(), "glm".into()),
            ("x-sparksmith-tier".into(), "frontier".into()),
            ("x-sparksmith-knowledge".into(), "esp32, usbc".into()),
            ("x-sparksmith-compacted".into(), "4".into()),
        ];
        let meta = RelayTelemetry::from_headers(&headers);
        assert_eq!(
            meta,
            Some(RelayTelemetry {
                mode: Some("eu-sovereign".into()),
                phase: Some("routing".into()),
                context_tokens: None,
                compacted_tokens: None,
            })
        );
        // Context & compaction token headers parse when valid and ignore out-of-range values.
        let ctx_headers = vec![
            ("X-Sparksmith-Context-Tokens".into(), "200000".into()),
            ("X-Sparksmith-Compacted-Tokens".into(), "42150".into()),
        ];
        assert_eq!(
            RelayTelemetry::from_headers(&ctx_headers),
            Some(RelayTelemetry {
                mode: None,
                phase: None,
                context_tokens: Some(200_000),
                compacted_tokens: Some(42_150),
            })
        );
        let invalid_ctx = vec![
            ("X-Sparksmith-Context-Tokens".into(), "99".into()),
            ("X-Sparksmith-Compacted-Tokens".into(), "0".into()),
        ];
        assert_eq!(RelayTelemetry::from_headers(&invalid_ctx), None);
        assert_eq!(RelayTelemetry::from_headers(&[]), None);
        assert_eq!(
            RelayTelemetry::from_headers(&[("content-type".into(), "application/json".into())]),
            None
        );
    }

    #[test]
    fn design_phase_headers_aliases_and_inference() {
        let canonical = [
            (DesignPhase::Qa, "qa"),
            (DesignPhase::PartDesign, "part_design"),
            (DesignPhase::Schematic, "schematic"),
            (DesignPhase::Floorplan, "floorplan"),
            (DesignPhase::Placement, "placement"),
            (DesignPhase::Routing, "routing"),
            (DesignPhase::Repair, "repair"),
            (DesignPhase::Fabrication, "fabrication"),
            (DesignPhase::VisualCritique, "visual_critique"),
            (DesignPhase::GeneralEdit, "general_edit"),
        ];
        for (phase, header) in canonical {
            assert_eq!(phase.as_header(), header);
            assert_eq!(DesignPhase::parse_header(header), Some(phase));
        }
        assert_eq!(
            DesignPhase::parse_header("part-design"),
            Some(DesignPhase::PartDesign)
        );
        assert_eq!(
            DesignPhase::parse_header("characterize"),
            Some(DesignPhase::Floorplan)
        );
        assert_eq!(
            DesignPhase::parse_header("visual"),
            Some(DesignPhase::VisualCritique)
        );
        assert_eq!(
            DesignPhase::parse_header("dfm"),
            Some(DesignPhase::Fabrication)
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("build-board", "anchor_lock"),
            DesignPhase::Floorplan
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("build-board", "place_options"),
            DesignPhase::Placement
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("build-board", "autoroute_loop"),
            DesignPhase::Routing
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("build-board", "visual_critique"),
            DesignPhase::VisualCritique
        );
        assert_eq!(
            DesignPhase::infer_from_tool_call("apply", Some("schematic.connect_net_label")),
            Some(DesignPhase::Schematic)
        );
        assert_eq!(
            DesignPhase::infer_from_tool_call("act", Some("layout.autoroute")),
            Some(DesignPhase::Routing)
        );
        assert_eq!(
            DesignPhase::infer_from_tool_call("act", Some("view.render_snapshot")),
            Some(DesignPhase::VisualCritique)
        );
        assert_eq!(
            DesignPhase::infer_from_tool_call("act", Some("fabrication.generate")),
            Some(DesignPhase::Fabrication)
        );
        assert_eq!(
            DesignPhase::infer_from_context(
                "The window shows: {\"workspace\":\"pcb\",\"view\":\"floorplan\"}"
            ),
            DesignPhase::Floorplan
        );

        // Exhaustive parity check against all 38 canonical + relay-accepted spellings.
        let table = sparksmith_hub_contract::ai::DesignPhase::ACCEPTED_HEADER_SPELLING_TABLE;
        assert_eq!(table.len(), 38);
        for &(spelling, contract_phase) in table {
            let expected = DesignPhase::from(contract_phase);
            assert_eq!(
                DesignPhase::parse_header(spelling),
                Some(expected),
                "parse_header mismatch for relay spelling {spelling:?}"
            );
            assert_eq!(
                DesignPhase::infer_from_workflow_step("", spelling),
                expected,
                "infer_from_workflow_step(\"\", {spelling:?}) mismatch"
            );
        }
        assert_eq!(
            DesignPhase::parse_header("requirements"),
            Some(DesignPhase::PartDesign)
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("", "requirements"),
            DesignPhase::PartDesign
        );
        assert_eq!(
            DesignPhase::parse_header("architecture"),
            Some(DesignPhase::PartDesign)
        );
        assert_eq!(
            DesignPhase::infer_from_workflow_step("", "architecture"),
            DesignPhase::PartDesign
        );
    }

    #[test]
    fn ai_privacy_mode_round_trips() {
        for (mode, wire) in [
            (AiPrivacyMode::EuSovereign, "eu-sovereign"),
            (AiPrivacyMode::EuHybrid, "eu-hybrid"),
            (AiPrivacyMode::Frontier, "frontier"),
        ] {
            assert_eq!(mode.as_header(), wire);
            assert_eq!(AiPrivacyMode::parse_header(wire), Some(mode));
        }
    }
}
