//! The `assist.*` entries a workflow run uses: their parameters and
//! replies (`docs/assistant-panel.md` §3.1, §2.3). This is the signature
//! only. The entries join the catalog, in the `assist` module, with the
//! runner (W1) and the built-in agent (S6), declared there with
//! `declare_entries!` like every other entry:
//!
//! | Entry | Kind, class | Parameters | Reply |
//! |---|---|---|---|
//! | `assist.workflows` | query, read | [`WorkflowsParams`] | [`WorkflowsReply`] |
//! | `assist.offer` | show, show (a window; headless `host.unavailable`) | [`OfferParams`] | [`OfferReply`] |
//! | `assist.ask` | show, show (a window's chat; elsewhere `host.unavailable`) | [`super::ask::AskParams`] | [`super::ask::AskReply`] |
//! | `assist.step_result` | query, read (changes no document) | [`StepResultParams`] | [`StepResultReply`] |
use super::{InputType, Problem};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The most workflows `assist.workflows` lists by default.
pub const DEFAULT_LIMIT: u32 = 20;
/// The most it lists at all.
pub const MAX_LIMIT: u32 = 100;
/// The longest search text and `why`, in bytes.
pub const MAX_QUERY: usize = 400;

/// `assist.workflows`: the workflows this host has, ranked by `text`
/// against their title, summary and intents (the same fields as the
/// chat's index).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowsParams {
    /// What the person asked; every workflow when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// At most this many ([`DEFAULT_LIMIT`] when absent, at most
    /// [`MAX_LIMIT`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    /// Also list those that cannot run here, with the reason.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unavailable: bool,
}

/// The reply of `assist.workflows`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkflowsReply {
    pub workflows: Vec<WorkflowSummary>,
}

/// One workflow as listed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorkflowSummary {
    pub id: String,
    pub version: String,
    pub title: String,
    pub summary: String,
    pub intents: Vec<String>,
    /// `shipped` or `user`.
    pub source: super::Source,
    /// Its inputs, so an offer can fill what the conversation already has.
    pub inputs: Vec<InputSummary>,
    /// Empty when it can run here; else why not, each reason naming what
    /// is missing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub why_not: Vec<String>,
}

/// One input as listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct InputSummary {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: InputType,
    pub title: String,
    /// What the input holds, as the workflow says (a part's name: its
    /// maker and its complete part number).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub help: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub optional: bool,
}

/// `assist.offer`: show the workflow card with the inputs the model
/// already has. Changes no document; the person answers on the card (Use
/// it, Just chat), and the chat tells the model which.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OfferParams {
    /// The workflow's id.
    pub workflow: String,
    /// Inputs already known, by name, in the person's words; each is
    /// checked against its input.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub inputs: Map<String, Value>,
    /// One sentence on why it fits, shown on the card.
    pub why: String,
}

/// The reply of `assist.offer`: the card is shown. The person's answer
/// arrives as the next message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OfferReply {
    /// The card's id in the conversation.
    pub card: String,
    /// The required inputs the card will still ask for.
    pub missing: Vec<String>,
}

/// `assist.step_result`: a model step's answer. It ends the step when the
/// answer fits the step's `output`; otherwise the problems name each field
/// and the step goes on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StepResultParams {
    /// The step's id, as the step's goal names it.
    pub step: String,
    /// The answer: an object with the fields of the step's output.
    pub result: Value,
}

/// The reply of `assist.step_result`, in the shape of
/// `library.review_check`'s.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StepResultReply {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<FieldProblem>,
    /// An answer that would pass, when the workflow gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<Value>,
}

/// One problem with an answer: the field, as a pointer into it, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FieldProblem {
    pub at: String,
    pub message: String,
}

impl From<Problem> for FieldProblem {
    fn from(p: Problem) -> Self {
        Self {
            at: p.at,
            message: p.message,
        }
    }
}

/// Refusal sent by an external agent when it cannot answer a yielded model step.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowRefusal {
    pub code: String,
    pub message: String,
}

/// `assist.workflow_start`: start a WASM workflow run driven step-by-step by an
/// external agent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStartParams {
    /// Expected document revision (matches `Class::Edit` contract).
    pub expected_revision: u64,
    /// Workflow id (for example `part-design` or `kicad-import`).
    pub workflow: String,
    /// Workflow inputs by name; `files` inputs take paths as a list of strings.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub inputs: Map<String, Value>,
    /// Optional harness name; defaults to the workflow's fallback/first harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// Automatically accept recommended decisions and primary card actions.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_recommended: bool,
}

/// `assist.workflow_submit`: deliver an answer for the current yielded step of
/// an active external workflow run and advance to the next yield or completion.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowSubmitParams {
    /// Expected document revision (matches `Class::Edit` contract).
    pub expected_revision: u64,
    /// Run id returned by `assist.workflow_start`.
    pub run_id: String,
    /// Single JSON answer for a `needs_model` yield (`samples == 1`, or with `broadcast: true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Value>,
    /// Multiple JSON answers for a `needs_model` yield (`samples >= 1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<Value>>,
    /// Broadcast a single `answer` across all requested samples when `samples > 1`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub broadcast: bool,
    /// Explicit refusal for a `needs_model` yield when the agent cannot answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<WorkflowRefusal>,
    /// Action id for `needs_item` or `needs_decision` (`choose`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Answer payload (`ItemAnswer` for `needs_item`, or `{"value": "..."}` for `needs_decision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Value>,
    /// Shorthand candidate value for `needs_decision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Accept the recommended candidate or primary card action for this yield.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub accept_recommended: bool,
    /// Who submitted the answer (`"agent"` or `"person"`). Defaults to `"agent"`
    /// for external/CLI/MCP workflow drivers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

/// `assist.workflow_status`: inspect the current yielded step or completion
/// state of an active external workflow run without advancing it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkflowStatusParams {
    /// Run id returned by `assist.workflow_start`.
    pub run_id: String,
}
