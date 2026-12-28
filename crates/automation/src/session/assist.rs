//! The `assist` module (extension ABI S6): what an agent reads and builds
//! that is not the document.
//!
//! - **Attached documents.** A host lends the session the documents a run
//!   was given ([`Documents`]: a datasheet's page text and rendered pages);
//!   `assist.document_text` and `assist.document_page` read them by title.
//!   Nothing is read from a path here, so the entries stay out of `files`.
//!   A session without attached documents refuses both, saying so.
//! - **Working pinout documents.** `assist.pinout_edit` builds a pinout
//!   document in chunks behind a handle (`pin_1`, …), so no single call has
//!   to carry a 100-row document; `assist.pinout_preview` previews it with
//!   `library.pinout_preview` and `assist.pinout_apply` imports exactly
//!   what was last previewed, by its base, without the document being sent
//!   again. A handle lasts as long as the session; a call may leave it out
//!   while one working document exists. Nothing here changes the project
//!   until `assist.pinout_apply`, which is one `library.pinout_apply`.
//! - **Workflows** (W1). A host lends the session the workflows it offers
//!   ([`Session::lend_workflows`]); `assist.workflows` lists them, ranked
//!   by a request's text. A workflow run opens one model step at a time
//!   ([`Session::open_step`]); `assist.step_result` checks the model's
//!   answer against that step's output, and the runner takes an accepted
//!   answer as the step's result. Neither changes the project.
use super::Session;
use crate::workflow::entries::{
    DEFAULT_LIMIT, FieldProblem, MAX_LIMIT, MAX_QUERY, StepResultParams, StepResultReply,
    WorkflowStartParams, WorkflowStatusParams, WorkflowSubmitParams, WorkflowSummary,
    WorkflowsParams, WorkflowsReply,
};
use crate::workflow::{Listed, Output};
use crate::{Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sparksmith_core::functions::MAX_FUNCTIONS;
use sparksmith_core::library::pinout::{
    MAX_PINOUT_PERIPHERALS, MAX_PINOUT_PINS, MAX_PINOUT_RULES, MAX_PINOUT_VARIANTS,
    MAX_ROW_NUMBERS, PinoutAccept, PinoutTarget,
};
use sparksmith_core::{LibraryCommand, Operation, Query};
use std::collections::BTreeMap;

/// Pin rows one `assist.pinout_edit` call may carry: about 8 000 output
/// tokens of JSON, so a call never approaches a request's output limit.
pub const MAX_EDIT_PINS: usize = 40;
/// Working documents one session holds at once.
pub const MAX_WORKING: usize = 8;
/// Pages one `assist.document_text` call returns.
pub const MAX_TEXT_PAGES: usize = 200;
/// Characters of one page an outline keeps.
pub const OUTLINE_PAGE_CHARS: usize = 240;
/// What a working document's handle starts with.
pub const HANDLE_PREFIX: &str = "pin_";
/// Findings, review items and changes a compact preview lists.
const MAX_PLAN_ITEMS: usize = 60;
/// The longest document title or handle a call may give, in bytes.
const MAX_NAME: usize = 256;

/// Documents a host attached for a run: read by title, never by path.
pub trait Documents: Send {
    /// The attached documents' titles, in order.
    fn titles(&self) -> Vec<String>;
    /// The text of `pages` (1-based; every page when empty) of `document`,
    /// each page marked `=== page N ===`.
    fn text(&mut self, document: &str, pages: &[u32]) -> std::result::Result<String, String>;
    /// Page `page` of `document`, rendered.
    fn page(&mut self, document: &str, page: u32) -> std::result::Result<PageImage, String>;
    /// Lazily load and register a PDF at `path` (already validated against
    /// `Grant::folders`), returning its document title for `text`/`page`.
    fn load_pdf(&mut self, _path: &std::path::Path) -> std::result::Result<String, String> {
        Err("on-demand PDF loading by path is not enabled in this session".into())
    }
}

/// A rendered page: a line for the reader and the image.
#[derive(Clone, Debug)]
pub struct PageImage {
    pub text: String,
    pub media_type: String,
    /// Base64.
    pub data: String,
}

/// The requested pages as full text or as an outline.
#[derive(Serialize, JsonSchema)]
#[serde(untagged)]
pub(super) enum DocumentTextReply {
    Full { document: String, text: String },
    Outline { document: String, outline: String },
}

#[derive(Serialize, JsonSchema)]
pub(super) struct DocumentPageReply {
    document: String,
    page: u32,
    text: String,
    image: EncodedImage,
}

#[derive(Serialize, JsonSchema)]
struct EncodedImage {
    media_type: String,
    data: String,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct PinoutEditReply {
    handle: String,
    changed: BTreeMap<&'static str, usize>,
    /// Rows this edit replaced under another name (`r26: IO26, now GND`):
    /// two answers for one row that disagree, for the caller to settle.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    renamed: Vec<String>,
    document: DocumentSummary,
}

/// External-agent inverted workflow driver lent to a session for
/// `assist.workflow_start`, `assist.workflow_submit` and
/// `assist.workflow_status`.
pub trait WorkflowDriver: Send {
    /// Start a workflow run and advance until the first yield or completion.
    fn start(
        &mut self,
        session: &mut Session,
        grant: &crate::Grant,
        params: WorkflowStartParams,
    ) -> Result<Value>;

    /// Submit an answer to a yielded step and advance to the next yield or completion.
    fn submit(
        &mut self,
        session: &mut Session,
        grant: &crate::Grant,
        params: WorkflowSubmitParams,
    ) -> Result<Value>;

    /// Inspect the current yield or completion state without advancing.
    fn status(&self, params: &WorkflowStatusParams) -> Result<Value>;
}

/// The session's `assist` state: attached documents, working pinouts, the
/// workflows lent, the open model step and the external workflow driver.
#[derive(Default)]
pub(crate) struct Assist {
    documents: Option<Box<dyn Documents>>,
    working: BTreeMap<String, Working>,
    workflows: Option<Vec<Listed>>,
    step: Option<OpenStep>,
    workflow_driver: Option<Box<dyn WorkflowDriver>>,
    active_grant: Option<crate::Grant>,
}

/// A workflow run's open model step: its id and the shape of its answer.
#[derive(Clone, Debug, PartialEq)]
pub struct OpenStep {
    pub step: String,
    pub output: Output,
}

/// One working pinout document and what was last previewed from it.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Working {
    pinout: Map<String, Value>,
    /// The target, base and document of the last successful preview.
    previewed: Option<(Value, Value, Value)>,
}

/// `assist.document_text`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentTextParams {
    /// An attached document's title; may be left out when one is attached or when `path` is given.
    #[serde(default)]
    pub document: Option<String>,
    /// Optional path to a `.pdf` inside a granted folder to load and read on demand.
    #[serde(default)]
    pub path: Option<String>,
    /// Pages as `3`, `3-5` or `1, 4-6` (1-based); every page when left out.
    #[serde(default)]
    pub pages: Option<String>,
    /// Only each page's first lines (headings, figure and table titles),
    /// with the lines repeated on many pages (running headers) left out:
    /// a map of the document to find the pages worth reading in full.
    #[serde(default)]
    pub outline: bool,
}

/// `assist.document_page`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DocumentPageParams {
    /// An attached document's title; may be left out when one is attached or when `path` is given.
    #[serde(default)]
    pub document: Option<String>,
    /// Optional path to a `.pdf` inside a granted folder to load and render on demand.
    #[serde(default)]
    pub path: Option<String>,
    /// The 1-based page number, as the text marks it.
    pub page: u32,
}

/// Working pinout document selection and reset flags for `assist.pinout_edit`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutDocControl {
    /// The working document; may be left out while there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// Start another working document and answer with its handle.
    #[serde(default)]
    pub new: bool,
    /// Empty the working document first.
    #[serde(default)]
    pub clear: bool,
}

/// Top-level device, variant, and peripheral metadata patches for `assist.pinout_edit`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutHeaderPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<Map<String, Value>>,
    /// Replaces the variants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variants: Option<Vec<Map<String, Value>>>,
    /// Upserted by label.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub peripherals: Vec<Map<String, Value>>,
}

/// Pin row, function, and default patches for `assist.pinout_edit`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutPinsPatch {
    /// Upserted by row key, at most 40 a call.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upsert: Vec<Map<String, Value>>,
    /// Row keys to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<Value>,
    /// Take functions out of rows already in the document, after `upsert`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove_functions: Vec<FunctionRef>,
    /// Add a function to rows already in the document, after `remove_functions`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub add_functions: Vec<FunctionPatch>,
    /// Set (or clear) the default function of rows already in the document.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defaults: Vec<DefaultPatch>,
}

/// Pin-rule upsert and removal patches for `assist.pinout_edit`.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutRulesPatch {
    /// Upserted by label.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub upsert: Vec<Map<String, Value>>,
    /// Rule labels to remove.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remove: Vec<Value>,
}

/// `assist.pinout_edit`: change a working pinout document, all or nothing.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutEditParams {
    /// Working document handle and new/clear lifecycle controls.
    #[serde(default)]
    pub doc: PinoutDocControl,
    /// Format, device, variants, and peripherals metadata.
    #[serde(default)]
    pub header: PinoutHeaderPatch,
    /// Pin row upserts/removals, per-row function patches, and defaults.
    #[serde(default)]
    pub pins: PinoutPinsPatch,
    /// Pin rule upserts and removals.
    #[serde(default)]
    pub rules: PinoutRulesPatch,
}

/// One row's default function, by its label.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DefaultPatch {
    /// The row's key.
    pub row: String,
    /// One of the row's function labels; left out, the row has no default.
    #[serde(default)]
    pub default: Option<String>,
}

/// One function added to a row, by the row's key.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionPatch {
    /// The row's key.
    pub row: String,
    /// The function as a row lists it, with a text `label` the row does
    /// not have yet.
    pub function: Map<String, Value>,
}

/// One function of a row, by the row's key and the function's label.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FunctionRef {
    /// The row's key.
    pub row: String,
    /// The function's label.
    pub label: String,
}

/// `assist.pinout_preview`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkingPreviewParams {
    /// The working document; may be left out while there is one.
    #[serde(default)]
    pub handle: Option<String>,
    pub target: PinoutTarget,
    /// Replaces the working document before the preview.
    #[serde(default)]
    pub document: Option<Map<String, Value>>,
}

/// `assist.pinout_rows`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PinoutRowsParams {
    /// The working document; may be left out while there is one.
    #[serde(default)]
    pub handle: Option<String>,
    /// The first row to give, 1-based, in the document's order.
    pub from: usize,
    /// How many rows to give, at most 40 a call.
    pub count: usize,
}

/// `assist.pinout_rows`' answer: the rows asked for, as far as the
/// document has them.
#[derive(Serialize, JsonSchema)]
pub(super) struct PinoutRowsReply {
    handle: String,
    /// How many rows the document has.
    total: usize,
    rows: Vec<PinoutRowView>,
}

/// One row: where it stands, its key and name, its function labels and its
/// default.
#[derive(Serialize, JsonSchema)]
pub(super) struct PinoutRowView {
    /// Its place in the document, 1-based.
    at: usize,
    row: String,
    name: String,
    functions: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<String>,
}

/// `assist.pinout_apply`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkingApplyParams {
    /// The revision the import was prepared against.
    pub expected_revision: u64,
    /// The working document; may be left out while there is one.
    #[serde(default)]
    pub handle: Option<String>,
    /// The last preview's base, exactly; left out, the last preview's.
    #[serde(default)]
    #[schemars(with = "Option<String>")]
    pub base: Option<Value>,
    /// Rows to take; every row when left out.
    #[serde(default)]
    pub accept: Option<PinoutAccept>,
    /// The last preview's target when left out.
    #[serde(default)]
    pub target: Option<PinoutTarget>,
}

/// Whether a call of `entry` replaces a working pinout document with one
/// its `params` give, even when the call is then refused.
/// `assist.pinout_preview` given a `document` takes it as the working
/// document before it previews, and keeps it when the preview is refused,
/// so the model can correct it with `assist.pinout_edit`
/// ([`Session::working_preview`]). No other refused call keeps anything. A
/// replay cannot repeat a refused call, so the replay converter
/// ([`crate::mcp::replay`]) refuses a run that built on one.
pub(crate) fn takes_working_document(entry: &str, params: &Value) -> bool {
    entry == "assist.pinout_preview" && params.get("document").is_some_and(|d| !d.is_null())
}

fn refused(code: &str, message: String) -> Error {
    Error::refused(Box::new(crate::front::Error {
        code: code.to_owned(),
        message,
        ..crate::front::Error::default()
    }))
}

impl Session {
    /// Whether a document store is currently attached to this session.
    pub fn has_documents(&self) -> bool {
        self.assist.documents.is_some()
    }

    /// Lend the session `documents` for `assist.document_text` and
    /// `assist.document_page`, answering with what was attached before.
    pub fn attach_documents(
        &mut self,
        documents: Option<Box<dyn Documents>>,
    ) -> Option<Box<dyn Documents>> {
        std::mem::replace(&mut self.assist.documents, documents)
    }

    /// The working pinout documents, by handle.
    pub fn working_pinouts(&self) -> Map<String, Value> {
        self.assist
            .working
            .iter()
            .map(|(handle, w)| (handle.clone(), Value::Object(w.pinout.clone())))
            .collect()
    }

    /// Lend the session the workflows a host offers, for
    /// `assist.workflows`; `None` takes them back.
    pub fn lend_workflows(&mut self, workflows: Option<Vec<Listed>>) {
        self.assist.workflows = workflows;
    }

    /// The workflows lent to the session, for `assist.offer`.
    pub(crate) fn lent_workflows(&self) -> Option<&[Listed]> {
        self.assist.workflows.as_deref()
    }

    /// Open a workflow run's model step for `assist.step_result`, answering
    /// with the step open before; `None` closes it.
    pub fn open_step(&mut self, step: Option<OpenStep>) -> Option<OpenStep> {
        std::mem::replace(&mut self.assist.step, step)
    }

    /// Attach an external-agent workflow driver for `assist.workflow_start`,
    /// `assist.workflow_submit` and `assist.workflow_status`, returning any
    /// previously attached driver.
    pub fn attach_workflow_driver(
        &mut self,
        driver: Option<Box<dyn WorkflowDriver>>,
    ) -> Option<Box<dyn WorkflowDriver>> {
        std::mem::replace(&mut self.assist.workflow_driver, driver)
    }

    /// Snapshot working pinout documents (and their last preview state) so a
    /// persisted CLI workflow run can restore them across process restarts.
    pub fn export_working_pinouts(&self) -> Value {
        serde_json::to_value(&self.assist.working).unwrap_or_else(|_| json!({}))
    }

    /// Restore working pinout documents captured by
    /// [`Session::export_working_pinouts`].
    pub fn import_working_pinouts(&mut self, value: Value) -> Result<()> {
        if value.is_null() {
            self.assist.working.clear();
            return Ok(());
        }
        self.assist.working = serde_json::from_value(value)?;
        Ok(())
    }

    /// Record the caller's active grant for the duration of one front-door
    /// call so an attached [`WorkflowDriver`] runs plugin calls under the
    /// same grant.
    pub(crate) fn set_active_grant(&mut self, grant: Option<crate::Grant>) -> Option<crate::Grant> {
        std::mem::replace(&mut self.assist.active_grant, grant)
    }

    /// The caller's active grant for the current front-door call, or `None` for
    /// trusted Person/Operator callers.
    pub(crate) fn active_grant(&self) -> Option<&crate::Grant> {
        self.assist.active_grant.as_ref()
    }

    /// `assist.workflow_start`: start a workflow run on this session and
    /// advance until the first yield or completion.
    pub(super) fn workflow_start(&mut self, params: WorkflowStartParams) -> Result<Value> {
        let current = self.engine.revision();
        if params.expected_revision != current {
            return Err(Error::Document(sparksmith_core::Error::Stale {
                expected: params.expected_revision,
                actual: current,
            }));
        }
        let Some(mut driver) = self.assist.workflow_driver.take() else {
            return Err(refused(
                "assist.no_workflow_driver",
                "no external workflow driver is attached to this session".into(),
            ));
        };
        let grant = self
            .assist
            .active_grant
            .clone()
            .unwrap_or_else(|| crate::Grant::new(crate::Mode::AllowAll, Vec::new()));
        let reply = driver.start(self, &grant, params);
        self.assist.workflow_driver = Some(driver);
        reply
    }

    /// `assist.workflow_submit`: submit an answer for a yielded step of an
    /// active workflow run and advance to the next yield or completion.
    pub(super) fn workflow_submit(&mut self, params: WorkflowSubmitParams) -> Result<Value> {
        let current = self.engine.revision();
        if params.expected_revision != current {
            return Err(Error::Document(sparksmith_core::Error::Stale {
                expected: params.expected_revision,
                actual: current,
            }));
        }
        let Some(mut driver) = self.assist.workflow_driver.take() else {
            return Err(refused(
                "assist.no_workflow_driver",
                "no external workflow driver is attached to this session".into(),
            ));
        };
        let grant = self
            .assist
            .active_grant
            .clone()
            .unwrap_or_else(|| crate::Grant::new(crate::Mode::AllowAll, Vec::new()));
        let reply = driver.submit(self, &grant, params);
        self.assist.workflow_driver = Some(driver);
        reply
    }

    /// `assist.workflow_status`: inspect the current yield or completion
    /// state of an active workflow run without advancing it.
    pub(super) fn workflow_status(&self, params: &WorkflowStatusParams) -> Result<Value> {
        let Some(driver) = self.assist.workflow_driver.as_deref() else {
            return Err(refused(
                "assist.no_workflow_driver",
                "no external workflow driver is attached to this session".into(),
            ));
        };
        driver.status(params)
    }

    /// `assist.workflows`: the lent workflows ranked by `text` against each
    /// one's title, summary and intents; ties and an absent text by id.
    pub(super) fn workflows(&self, params: &WorkflowsParams) -> Result<Value> {
        let Some(listed) = &self.assist.workflows else {
            return Err(refused(
                "assist.no_workflows",
                "this host lent no workflows to this session; an MCP client finds them with prompts/list".into(),
            ));
        };
        let text = params.text.as_deref().unwrap_or_default();
        if text.len() > MAX_QUERY {
            return Err(refused(
                "assist.workflows",
                format!("give text of at most {MAX_QUERY} bytes"),
            ));
        }
        let words: Vec<String> = text
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() > 2)
            .map(str::to_lowercase)
            .collect();
        let mut ranked: Vec<(usize, WorkflowSummary)> = listed
            .iter()
            .filter(|l| params.unavailable || l.available())
            .map(|l| {
                let summary = summarise(l);
                let haystack = format!(
                    "{} {} {}",
                    summary.title,
                    summary.summary,
                    summary.intents.join(" ")
                )
                .to_lowercase();
                let score = words.iter().filter(|w| haystack.contains(*w)).count();
                (score, summary)
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
        let limit = params.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT) as usize;
        let reply = WorkflowsReply {
            workflows: ranked.into_iter().take(limit).map(|(_, s)| s).collect(),
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// `assist.step_result`: the answer checked against the open step's
    /// output.
    pub(super) fn step_result(&mut self, params: StepResultParams) -> Result<Value> {
        let Some(open) = &self.assist.step else {
            return Err(refused(
                "assist.no_step",
                "no workflow step is open in this session: assist.step_result answers a model step of a workflow run".into(),
            ));
        };
        if params.step != open.step {
            let shown: String = params.step.chars().take(64).collect();
            return Err(refused(
                "assist.step",
                format!(
                    "the open step is {}, not {shown}: answer with step {:?}",
                    open.step, open.step
                ),
            ));
        }
        let reply = match open.output.check_value(&params.result) {
            Ok(()) => {
                let state_problems = self.check_step_board_invariants(&open.step);
                if state_problems.is_empty() {
                    StepResultReply {
                        accepted: true,
                        problems: Vec::new(),
                        example: None,
                    }
                } else {
                    StepResultReply {
                        accepted: false,
                        problems: state_problems,
                        example: None,
                    }
                }
            }
            Err(problems) => StepResultReply {
                accepted: false,
                problems: problems.into_iter().map(Into::into).collect(),
                example: open.output.example.clone(),
            },
        };
        Ok(serde_json::to_value(reply)?)
    }

    /// Deterministic board-state exit guards for `build-board` model steps so
    /// a model cannot finish a stage with an empty schematic, locked anchors
    /// still sitting in the off-board staging area, unplaced parts, or zero
    /// routed copper tracks.
    fn check_step_board_invariants(&self, step: &str) -> Vec<FieldProblem> {
        const OFF_BOARD_MARGIN_MM: f64 = 5.0;
        let project = self.engine.project();
        let bounds = project.board().bounds();
        let is_off_board = |pos: [f64; 2]| {
            pos[0] < bounds.min[0] - OFF_BOARD_MARGIN_MM
                || pos[0] > bounds.max[0] + OFF_BOARD_MARGIN_MM
                || pos[1] < bounds.min[1] - OFF_BOARD_MARGIN_MM
                || pos[1] > bounds.max[1] + OFF_BOARD_MARGIN_MM
        };
        let designator_of = |id: sparksmith_core::Id| -> String {
            project
                .instances
                .iter()
                .find(|inst| inst.id == id)
                .map(|inst| inst.designator.clone())
                .unwrap_or_else(|| id.to_string())
        };
        let format_sample = |names: &[String]| -> String {
            let shown: Vec<&str> = names.iter().take(8).map(String::as_str).collect();
            if names.len() > 8 {
                format!("{} (+{} more)", shown.join(", "), names.len() - 8)
            } else {
                shown.join(", ")
            }
        };

        let mut problems = Vec::new();
        match step {
            "schematic_and_erc" => {
                if project.instances.is_empty() {
                    problems.push(FieldProblem {
                        at: "/project/instances".into(),
                        message: "schematic has 0 component instances: place and wire the schematic components before calling assist.step_result for schematic_and_erc".into(),
                    });
                } else if project.nets.is_empty() {
                    problems.push(FieldProblem {
                        at: "/project/nets".into(),
                        message: "schematic has 0 electrical nets: connect pins with schematic.connect_net_label before calling assist.step_result for schematic_and_erc".into(),
                    });
                }
            }
            "floorplan_anchor_lock" => {
                let locked_ids: std::collections::BTreeSet<sparksmith_core::Id> = project
                    .placements
                    .iter()
                    .filter(|p| p.locked)
                    .map(|p| p.instance)
                    .collect();
                let locked_off_board: Vec<String> = project
                    .placements
                    .iter()
                    .filter(|p| p.locked && is_off_board(p.position_mm()))
                    .map(|p| designator_of(p.instance))
                    .collect();
                if !locked_off_board.is_empty() {
                    problems.push(FieldProblem {
                        at: "/project/placements".into(),
                        message: format!(
                            "{} locked anchor(s) sit outside the board outline ({}): move each anchor onto the board with layout.move_parts before calling layout.lock_objects",
                            locked_off_board.len(),
                            format_sample(&locked_off_board)
                        ),
                    });
                }
                if !locked_ids.is_empty() {
                    let findings =
                        sparksmith_core::layout::checks(project, self.engine.check_settings());
                    let mut anchor_drc: Vec<String> = Vec::new();
                    let mut anchor_names: std::collections::BTreeSet<String> =
                        std::collections::BTreeSet::new();
                    for finding in &findings {
                        let relevant_code = matches!(
                            finding.code.as_str(),
                            "board.outside_outline"
                                | "board.courtyard_overlap"
                                | "board.clearance"
                                | "board.overlap"
                                | "board.fiducial_copper"
                                | "board.antenna_recessed"
                                | "keepout.pad"
                        );
                        if !relevant_code {
                            continue;
                        }
                        // Intra-footprint pad clearance/overlap (two pads of the same
                        // single instance) cannot be resolved by repositioning the anchor.
                        if matches!(finding.code.as_str(), "board.clearance" | "board.overlap")
                            && finding.objects.len() == 2
                            && matches!(
                                (&finding.objects[0], &finding.objects[1]),
                                (
                                    sparksmith_core::ObjectRef::Pad { instance: a, .. },
                                    sparksmith_core::ObjectRef::Pad { instance: b, .. }
                                ) if a == b
                            )
                        {
                            continue;
                        }
                        let mut touched_locked = false;
                        for obj in &finding.objects {
                            let inst_id = match *obj {
                                sparksmith_core::ObjectRef::Instance { id }
                                | sparksmith_core::ObjectRef::Pad { instance: id, .. }
                                | sparksmith_core::ObjectRef::PadVia { instance: id, .. } => {
                                    Some(id)
                                }
                                _ => None,
                            };
                            if let Some(id) = inst_id
                                && locked_ids.contains(&id)
                            {
                                touched_locked = true;
                                anchor_names.insert(designator_of(id));
                            }
                        }
                        if touched_locked {
                            anchor_drc.push(format!("[{}] {}", finding.code, finding.message));
                        }
                    }
                    if !anchor_drc.is_empty() {
                        let anchors: Vec<String> = anchor_names.into_iter().collect();
                        let shown: Vec<&str> =
                            anchor_drc.iter().take(5).map(String::as_str).collect();
                        let more = if anchor_drc.len() > 5 {
                            format!(" (+{} more)", anchor_drc.len() - 5)
                        } else {
                            String::new()
                        };
                        problems.push(FieldProblem {
                            at: "/project/placements".into(),
                            message: format!(
                                "{} locked anchor DRC violation(s) involving {} ({}{more}): unlock, reposition, or re-orient the colliding/off-board locked anchor(s) before finishing floorplan_anchor_lock",
                                anchor_drc.len(),
                                format_sample(&anchors),
                                shown.join("; "),
                            ),
                        });
                    }
                }
            }
            "placement_picker" => {
                let unplaced_ids = sparksmith_core::layout::sync_preview(project);
                if !unplaced_ids.is_empty() {
                    let unplaced_names: Vec<String> =
                        unplaced_ids.iter().map(|&id| designator_of(id)).collect();
                    let total_placeable = project.placements.len() + unplaced_ids.len();
                    problems.push(FieldProblem {
                        at: "/project/placements".into(),
                        message: format!(
                            "{} of {} board-placeable component(s) are still unplaced ({}): run plan.sample_placements and commit a candidate with plan.apply_option {{\"option_id\": \"option_a\"}} before finishing placement_picker",
                            unplaced_names.len(),
                            total_placeable,
                            format_sample(&unplaced_names)
                        ),
                    });
                } else if !project.instances.is_empty() && project.placements.is_empty() {
                    problems.push(FieldProblem {
                        at: "/project/placements".into(),
                        message: "board has 0 placed components: call plan.sample_placements and commit a candidate with plan.apply_option {\"option_id\": \"option_a\"} before finishing placement_picker".into(),
                    });
                }
                let off_board: Vec<String> = project
                    .placements
                    .iter()
                    .filter(|p| is_off_board(p.position_mm()))
                    .map(|p| designator_of(p.instance))
                    .collect();
                if !off_board.is_empty() {
                    problems.push(FieldProblem {
                        at: "/project/placements".into(),
                        message: format!(
                            "{} component(s) still sit outside the board outline ({}): unlock any off-board locks, run plan.sample_placements, and commit a legal option with plan.apply_option {{\"option_id\": \"option_a\"}} before finishing placement_picker",
                            off_board.len(),
                            format_sample(&off_board)
                        ),
                    });
                }
            }
            "autoroute_repair"
                if project.nets.iter().any(|n| n.terminals.len() >= 2)
                    && project.tracks.is_empty() =>
            {
                problems.push(FieldProblem {
                    at: "/project/tracks".into(),
                    message: "board has 0 routed copper tracks: run layout.autoroute (and layout.fill_refill for pours) before finishing autoroute_repair".into(),
                });
            }
            _ => {}
        }
        problems
    }

    /// The title `asked` names among the attached documents.
    fn document_title(&self, asked: Option<&str>) -> Result<String> {
        let Some(documents) = &self.assist.documents else {
            return Err(refused(
                "assist.no_documents",
                "no documents are attached to this session: an assistant run attaches its datasheets; read files with your own tools".into(),
            ));
        };
        let titles = documents.titles();
        match asked {
            Some(title) if titles.iter().any(|t| t == title) => Ok(title.to_owned()),
            None if titles.len() == 1 => Ok(titles.into_iter().next().unwrap_or_default()),
            _ => Err(refused(
                "assist.unknown_document",
                format!("give document as one of: {}", titles.join(", ")),
            )),
        }
    }

    /// Every page's text of an attached document (`asked`, or the one
    /// attached), by page number, with its title: what a verifier reads.
    pub(super) fn document_pages(
        &mut self,
        asked: Option<&str>,
    ) -> Result<(String, Vec<(u32, String)>)> {
        let title = self.document_title(bounded(asked)?)?;
        let documents =
            self.assist.documents.as_mut().ok_or_else(|| {
                refused("assist.no_documents", "no documents are attached".into())
            })?;
        let text = documents
            .text(&title, &[])
            .map_err(|why| refused("assist.document", why))?;
        let mut pages: Vec<(u32, String)> = Vec::new();
        for line in text.lines() {
            let marked = line
                .strip_prefix("=== page ")
                .and_then(|rest| rest.strip_suffix(" ==="))
                .and_then(|n| n.trim().parse::<u32>().ok());
            match (marked, pages.last_mut()) {
                (Some(n), _) => pages.push((n, String::new())),
                (None, Some((_, page))) => {
                    page.push_str(line);
                    page.push('\n');
                }
                (None, None) => {}
            }
        }
        Ok((title, pages))
    }

    /// `assist.review_report`: the run's report from its ledger alone.
    pub(super) fn review_report(params: &crate::review::ReviewReportParams) -> Result<Value> {
        crate::review::report_from_ledger(params)
            .and_then(|report| {
                serde_json::to_value(crate::review::ReviewReportReply { report })
                    .map_err(|e| e.to_string())
            })
            .map_err(|why| refused("assist.review_report", why))
    }

    fn resolve_document_title(
        &mut self,
        document: Option<&str>,
        path: Option<&str>,
    ) -> Result<String> {
        if let Some(raw_path) = path {
            let allowed: Vec<std::path::PathBuf> = self
                .active_grant()
                .map(|g| g.folders.clone())
                .unwrap_or_default();
            let resolved = super::folder_tools::resolve_granted_path(&allowed, raw_path)?;
            let documents = self.assist.documents.as_mut().ok_or_else(|| {
                refused("assist.no_documents", "no documents are attached".into())
            })?;
            return documents
                .load_pdf(&resolved)
                .map_err(|why| refused("assist.document", why));
        }
        self.document_title(bounded(document)?)
    }

    pub(super) fn document_text(&mut self, params: DocumentTextParams) -> Result<Value> {
        let title =
            self.resolve_document_title(params.document.as_deref(), params.path.as_deref())?;
        let pages = match params.pages.as_deref() {
            Some(text) => page_list(text).map_err(|why| refused("assist.pages", why))?,
            None => Vec::new(),
        };
        let documents =
            self.assist.documents.as_mut().ok_or_else(|| {
                refused("assist.no_documents", "no documents are attached".into())
            })?;
        let text = documents
            .text(&title, &pages)
            .map_err(|why| refused("assist.document", why))?;
        let reply = if params.outline {
            DocumentTextReply::Outline {
                document: title,
                outline: outline(&text),
            }
        } else {
            DocumentTextReply::Full {
                document: title,
                text,
            }
        };
        Ok(serde_json::to_value(reply)?)
    }

    pub(super) fn document_page(&mut self, params: DocumentPageParams) -> Result<Value> {
        let title =
            self.resolve_document_title(params.document.as_deref(), params.path.as_deref())?;
        let documents =
            self.assist.documents.as_mut().ok_or_else(|| {
                refused("assist.no_documents", "no documents are attached".into())
            })?;
        let page = documents
            .page(&title, params.page)
            .map_err(|why| refused("assist.document", why))?;
        Ok(serde_json::to_value(DocumentPageReply {
            document: title,
            page: params.page,
            text: page.text,
            image: EncodedImage {
                media_type: page.media_type,
                data: page.data,
            },
        })?)
    }

    /// Resolve a handle without allocating a slot. A new handle becomes
    /// live only when the caller inserts its completed working document.
    fn working_handle(&self, asked: Option<&str>, new: bool, make: bool) -> Result<String> {
        let asked = bounded(asked)?;
        if let Some(handle) = asked {
            if new {
                return Err(refused(
                    "assist.handle",
                    "give handle or new, not both".into(),
                ));
            }
            return if self.assist.working.contains_key(handle) {
                Ok(handle.to_owned())
            } else {
                Err(refused(
                    "assist.unknown_handle",
                    format!(
                        "no working pinout document has the handle {handle}; open ones: {}",
                        self.open_handles()
                    ),
                ))
            };
        }
        if !new {
            let mut open = self.assist.working.keys();
            match (open.next(), open.next()) {
                (Some(only), None) => return Ok(only.clone()),
                (Some(_), Some(_)) => {
                    return Err(refused(
                        "assist.ambiguous_handle",
                        format!(
                            "several working pinout documents are open ({}): give handle",
                            self.open_handles()
                        ),
                    ));
                }
                (None, _) if !make => {
                    return Err(refused(
                        "assist.no_working_document",
                        "there is no working pinout document: build one with assist.pinout_edit"
                            .into(),
                    ));
                }
                (None, _) => {}
            }
        }
        if self.assist.working.len() >= MAX_WORKING {
            return Err(refused(
                "assist.limit",
                format!(
                    "{MAX_WORKING} working pinout documents are open, as many as a session holds"
                ),
            ));
        }
        // Working documents live for the whole session and are never removed.
        // The capacity check above bounds both this addition and the handle.
        Ok(format!("{HANDLE_PREFIX}{}", self.assist.working.len() + 1))
    }

    /// The working pinout document `handle` names, or the only one open.
    pub(super) fn working_document(&self, handle: Option<&str>) -> Result<Map<String, Value>> {
        let handle = self.working_handle(handle, false, false)?;
        Ok(self
            .assist
            .working
            .get(&handle)
            .map(|w| w.pinout.clone())
            .unwrap_or_default())
    }

    fn open_handles(&self) -> String {
        let open: Vec<&str> = self.assist.working.keys().map(String::as_str).collect();
        if open.is_empty() {
            "none".into()
        } else {
            open.join(", ")
        }
    }

    /// `assist.pinout_edit`: the working document changed all or nothing.
    pub(super) fn pinout_edit(&mut self, params: PinoutEditParams) -> Result<Value> {
        if params.pins.upsert.len() > MAX_EDIT_PINS {
            return Err(refused(
                "assist.pinout_edit",
                format!(
                    "send at most {MAX_EDIT_PINS} pin rows a call; split the rows over several calls"
                ),
            ));
        }
        let handle = self.working_handle(params.doc.handle.as_deref(), params.doc.new, true)?;
        let mut working = self
            .assist
            .working
            .get(&handle)
            .cloned()
            .unwrap_or_default();
        let mut doc = if params.doc.clear {
            Map::new()
        } else {
            std::mem::take(&mut working.pinout)
        };
        let mut renamed = Vec::new();
        let changes = edit(&mut doc, params, &mut renamed).map_err(|why| {
            refused(
                "assist.pinout_edit",
                format!("{why}; the working document is unchanged"),
            )
        })?;
        let summary = document_summary(&doc);
        working.pinout = doc;
        self.assist.working.insert(handle.clone(), working);
        Ok(serde_json::to_value(PinoutEditReply {
            handle,
            changed: changes,
            renamed,
            document: summary,
        })?)
    }

    /// `assist.pinout_rows`: a run of the working document's rows, so a
    /// caller reading a long pin table keeps only the rows in hand.
    pub(super) fn pinout_rows(&mut self, params: PinoutRowsParams) -> Result<Value> {
        if params.from == 0 || params.count == 0 || params.count > MAX_EDIT_PINS {
            return Err(refused(
                "assist.pinout_rows",
                format!(
                    "give from (the first row, 1-based) and count (1 to {MAX_EDIT_PINS} rows a call)"
                ),
            ));
        }
        let handle = self.working_handle(params.handle.as_deref(), false, false)?;
        let empty = Vec::new();
        let pins = self
            .assist
            .working
            .get(&handle)
            .and_then(|w| w.pinout.get("pins"))
            .and_then(Value::as_array)
            .unwrap_or(&empty);
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let rows = pins
            .iter()
            .enumerate()
            .skip(params.from - 1)
            .take(params.count)
            .map(|(at, pin)| PinoutRowView {
                at: at + 1,
                row: text(&pin["row"]),
                name: text(&pin["name"]),
                functions: pin["functions"]
                    .as_array()
                    .map(|fs| fs.iter().map(|f| text(&f["label"])).collect())
                    .unwrap_or_default(),
                default: pin["default"].as_str().map(str::to_owned),
            })
            .collect();
        Ok(serde_json::to_value(PinoutRowsReply {
            handle,
            total: pins.len(),
            rows,
        })?)
    }

    /// `assist.pinout_preview`: the working document (or the given one,
    /// which replaces it) through `library.pinout_preview`, compacted.
    pub(super) fn working_preview(&mut self, params: WorkingPreviewParams) -> Result<Value> {
        // A preview of a given document starts a working document for it.
        let make = params.document.is_some();
        let handle = self.working_handle(params.handle.as_deref(), false, make)?;
        let mut working = self
            .assist
            .working
            .get(&handle)
            .cloned()
            .unwrap_or_default();
        if let Some(document) = params.document {
            working.pinout = document;
        }
        if working.pinout.is_empty() {
            return Err(refused(
                "assist.pinout_empty",
                "the working pinout document is empty: build it with assist.pinout_edit first"
                    .into(),
            ));
        }
        let target = serde_json::to_value(&params.target)?;
        let document = Value::Object(working.pinout.clone());
        working.previewed = None;
        let preview = serde_json::from_value::<Query>(json!({
            "query": "library.pinout_preview",
            "params": {"target": target, "document": document, "detail": true},
        }));
        let answer = match preview {
            Ok(query) => self
                .engine
                .query_using(
                    query,
                    &self.sources.context(),
                    Some(&sparksmith_solidcraft::footprint::SketchEvaluator),
                )
                .map_err(Error::from)
                .and_then(|result| Ok(serde_json::to_value(result)?)),
            Err(error) => Err(Error::from(error)),
        };
        let result = match answer {
            Ok(result) => result,
            Err(error) => {
                self.assist.working.insert(handle, working);
                return Err(error);
            }
        };
        // Query results come tagged (`{"report": …, "result": …}`).
        let plan = result.get("result").unwrap_or(&result).clone();
        working.previewed = Some((target, plan["base"].clone(), document));
        self.assist.working.insert(handle.clone(), working);
        let mut reply = compact_plan(&plan);
        reply["handle"] = json!(handle);
        Ok(reply)
    }

    /// `assist.pinout_apply`: `library.pinout_apply` with exactly the
    /// document last previewed, refusing a working document changed since.
    pub(super) fn working_apply(&mut self, params: WorkingApplyParams) -> Result<Value> {
        let handle = self.working_handle(params.handle.as_deref(), false, false)?;
        let working = self
            .assist
            .working
            .get(&handle)
            .cloned()
            .unwrap_or_default();
        let (target, base, document) =
            apply_inputs(&working, &params).map_err(|why| refused("assist.pinout_apply", why))?;
        let accept = params
            .accept
            .map(serde_json::to_value)
            .transpose()?
            .unwrap_or_else(|| json!({"accept": "all"}));
        let operation: Operation = serde_json::from_value(json!({
            "editor": "Library",
            "operation": {"command": "library.pinout_apply", "params": {
                "target": target, "document": document, "base": base, "accept": accept,
            }},
        }))?;
        if !matches!(
            operation,
            Operation::Library(LibraryCommand::PinoutApply(_))
        ) {
            return Err(refused("assist.pinout_apply", "not a pinout import".into()));
        }
        self.apply(params.expected_revision, operation)
    }
}

/// `text` when within bounds.
fn bounded(text: Option<&str>) -> Result<Option<&str>> {
    match text {
        Some(text) if text.len() > MAX_NAME => Err(refused(
            "arguments.invalid",
            format!("a name of {} bytes; at most {MAX_NAME}", text.len()),
        )),
        other => Ok(other),
    }
}

/// The pages of `text` (each marked `=== page N ===`, as
/// [`Documents::text`] gives them) by their first lines, up to
/// [`OUTLINE_PAGE_CHARS`] each. A line on at least a third of the pages
/// (and on three or more) is a running header or footer and is left out.
fn outline(text: &str) -> String {
    let mut pages: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        let marker = line
            .strip_prefix("=== page ")
            .and_then(|rest| rest.strip_suffix(" ==="))
            .filter(|n| n.parse::<u32>().is_ok());
        match (marker, pages.last_mut()) {
            (Some(number), _) => pages.push((number, Vec::new())),
            (None, Some((_, lines))) => {
                let line = line.trim();
                if !line.is_empty() {
                    lines.push(line);
                }
            }
            (None, None) => {}
        }
    }
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (_, lines) in &pages {
        let mut once: Vec<&str> = lines.clone();
        once.sort_unstable();
        once.dedup();
        for line in once {
            *seen.entry(line).or_insert(0) += 1;
        }
    }
    let running = |line: &str| {
        let n = seen.get(line).copied().unwrap_or(0);
        n >= 3 && n * 3 >= pages.len()
    };
    let mut out = String::new();
    for (number, lines) in &pages {
        let mut head = String::new();
        for line in lines.iter().filter(|l| !running(l)) {
            if head.len() >= OUTLINE_PAGE_CHARS {
                break;
            }
            if !head.is_empty() {
                head.push_str(" | ");
            }
            head.push_str(line);
        }
        if head.len() > OUTLINE_PAGE_CHARS {
            let mut end = OUTLINE_PAGE_CHARS;
            while !head.is_char_boundary(end) {
                end -= 1;
            }
            head.truncate(end);
            head.push('…');
        }
        if head.is_empty() {
            head.push_str("(no text: a drawing or a blank page)");
        }
        out.push_str(&format!("{number}: {head}\n"));
    }
    out
}

/// `1, 3-5` as page numbers, in order, without repeats.
fn page_list(text: &str) -> std::result::Result<Vec<u32>, String> {
    let mut pages = Vec::new();
    for part in text.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        let number = |n: &str| {
            n.trim()
                .parse::<u32>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(|| format!("pages: {part} is not a page or a range such as 3-5"))
        };
        let (from, to) = match part.split_once('-') {
            Some((a, b)) => (number(a)?, number(b)?),
            None => (number(part)?, number(part)?),
        };
        if from > to {
            return Err(format!("pages: {part} runs backwards"));
        }
        for page in from..=to {
            if !pages.contains(&page) {
                pages.push(page);
            }
            if pages.len() > MAX_TEXT_PAGES {
                return Err(format!("pages: at most {MAX_TEXT_PAGES} pages a call"));
            }
        }
    }
    Ok(pages)
}

/// Normalize Unicode dashes (en-dash, em-dash, minus) to ASCII hyphen so
/// typographic dash differences (`1D-` vs `1D–`) are not flagged as renames.
fn normalize_dash(s: &str) -> String {
    s.trim().replace(['\u{2013}', '\u{2014}', '\u{2212}'], "-")
}

/// Apply `params`' changes to `doc`; the change counts, or why not.
/// The rows of `pins` that replace a row of `doc` under another name, each
/// as `row: old name, now new name`.
fn renamed_rows(doc: &Map<String, Value>, pins: &[Map<String, Value>]) -> Vec<String> {
    let held = doc.get("pins").and_then(Value::as_array);
    pins.iter()
        .filter_map(|pin| {
            let row = pin.get("row")?.as_str()?;
            let now = pin.get("name")?.as_str()?;
            let was = held?
                .iter()
                .find(|p| p["row"].as_str() == Some(row))?
                .get("name")?
                .as_str()?;
            (!normalize_dash(was).eq_ignore_ascii_case(&normalize_dash(now)))
                .then(|| format!("{row}: {was}, now {now}"))
        })
        .collect()
}

fn edit(
    doc: &mut Map<String, Value>,
    params: PinoutEditParams,
    renamed: &mut Vec<String>,
) -> std::result::Result<BTreeMap<&'static str, usize>, String> {
    let mut changes = BTreeMap::new();
    if let Some(format) = params.header.format {
        doc.insert("format".into(), format);
    }
    if let Some(device) = params.header.device {
        doc.insert("device".into(), Value::Object(device));
    }
    if let Some(variants) = params.header.variants {
        if variants.len() > MAX_PINOUT_VARIANTS {
            return Err(format!("at most {MAX_PINOUT_VARIANTS} variants"));
        }
        doc.insert(
            "variants".into(),
            Value::Array(variants.into_iter().map(Value::Object).collect()),
        );
    }
    let (a, r) = upsert_peripherals(doc, params.header.peripherals, MAX_PINOUT_PERIPHERALS)?;
    changes.insert("peripherals added", a);
    changes.insert("peripherals replaced", r);
    let mut pins = params.pins.upsert;
    for pin in &mut pins {
        printed_numbers(pin)?;
    }
    renamed.extend(renamed_rows(doc, &pins));
    let (a, r) = upsert(doc, "pins", "row", pins, MAX_PINOUT_PINS)?;
    changes.insert("pins added", a);
    changes.insert("pins replaced", r);
    let (a, r) = upsert(doc, "rules", "label", params.rules.upsert, MAX_PINOUT_RULES)?;
    changes.insert("rules added", a);
    changes.insert("rules replaced", r);
    changes.insert(
        "pins removed",
        remove(doc, "pins", "row", &params.pins.remove),
    );
    changes.insert(
        "rules removed",
        remove(doc, "rules", "label", &params.rules.remove),
    );
    changes.insert(
        "functions removed",
        remove_functions(doc, &params.pins.remove_functions)?,
    );
    changes.insert(
        "functions added",
        add_functions(doc, params.pins.add_functions)?,
    );
    changes.insert("defaults set", set_defaults(doc, &params.pins.defaults)?);
    changes.retain(|_, n| *n > 0);
    Ok(changes)
}

/// A row's numbers as the table prints them, one row still: a variant's
/// number given as text that lists several (`"1, 2, 26, 72~90"`) becomes
/// the list of each, ranges expanded, so the row is one terminal on every
/// pad it names. A malformed range refuses the edit, naming it.
/// `device_nc` and `reserved` rows are refused if any variant names more
/// than one pin number, because non-electrical pins are not electrically
/// tied and must each have their own row.
fn printed_numbers(pin: &mut Map<String, Value>) -> std::result::Result<(), String> {
    let non_electrical_class = pin
        .get("class")
        .and_then(Value::as_str)
        .filter(|c| matches!(*c, "device_nc" | "reserved"))
        .map(str::to_owned);
    let row = pin
        .get("row")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let Some(Value::Object(numbers)) = pin.get_mut("number") else {
        return Ok(());
    };
    for value in numbers.values_mut() {
        match value {
            Value::String(text) => {
                let each = expand_numbers(text)?;
                if each.len() > 1 {
                    if let Some(class) = &non_electrical_class {
                        return Err(format!(
                            "pin row '{row}' is class {class} with {} pin numbers ({text}): \
                             device_nc and reserved pins are not electrically tied and must each have their own row",
                            each.len()
                        ));
                    }
                    *value = Value::Array(each.into_iter().map(Value::String).collect());
                }
            }
            Value::Array(arr) if arr.len() > 1 => {
                if let Some(class) = &non_electrical_class {
                    return Err(format!(
                        "pin row '{row}' is class {class} with {} pin numbers: \
                         device_nc and reserved pins are not electrically tied and must each have their own row",
                        arr.len()
                    ));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// The pin numbers `text` prints: a list separated by commas or
/// semicolons, each a number or a range `A~B` or `A-B` of numbers with
/// the same letters before them (`72~90`, `A1-A4`). A `-` between other
/// things is part of one number (`EP-1`). A range that does not read, runs
/// backwards, mixes letters, or names more than [`MAX_ROW_NUMBERS`]
/// numbers is refused with its words.
pub(crate) fn expand_numbers(text: &str) -> std::result::Result<Vec<String>, String> {
    // A number's letters and its count (`A12` → ("A", 12)).
    fn split(token: &str) -> Option<(&str, u32)> {
        let at = token.find(|c: char| c.is_ascii_digit())?;
        let (letters, digits) = token.split_at(at);
        if letters.chars().any(|c| c.is_ascii_digit()) {
            return None;
        }
        Some((letters, digits.parse().ok()?))
    }
    let mut out = Vec::new();
    for token in text
        .split([',', ';'])
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        let ranged = token.split_once('~').or_else(|| {
            token
                .split_once('-')
                .filter(|(a, b)| split(a.trim()).is_some() && split(b.trim()).is_some())
        });
        let Some((a, b)) = ranged else {
            out.push(token.to_owned());
            continue;
        };
        let bad =
            || format!("the pin numbers \"{token}\" are not a range of numbers such as 72~90");
        let ((la, from), (lb, to)) = (
            split(a.trim()).ok_or_else(bad)?,
            split(b.trim()).ok_or_else(bad)?,
        );
        if la != lb || to < from {
            return Err(bad());
        }
        let count = usize::try_from(to - from + 1).unwrap_or(usize::MAX);
        if out.len().saturating_add(count) > MAX_ROW_NUMBERS {
            return Err(format!(
                "the pin numbers \"{text}\" name more than {MAX_ROW_NUMBERS} pins in one row"
            ));
        }
        out.extend((from..=to).map(|n| format!("{la}{n}")));
    }
    if out.len() > MAX_ROW_NUMBERS {
        return Err(format!(
            "the pin numbers \"{text}\" name more than {MAX_ROW_NUMBERS} pins in one row"
        ));
    }
    Ok(out)
}

/// Take each function out of its row: the row must be in the document,
/// have the label, and not have it as its default. How many were taken.
fn remove_functions(
    doc: &mut Map<String, Value>,
    taken: &[FunctionRef],
) -> std::result::Result<usize, String> {
    if taken.len() > MAX_PINOUT_PINS {
        return Err(format!("at most {MAX_PINOUT_PINS} functions a call"));
    }
    let Some(Value::Array(pins)) = doc.get_mut("pins") else {
        return match taken.first() {
            Some(one) => Err(format!("no row {} in the document", one.row)),
            None => Ok(0),
        };
    };
    for one in taken {
        let Some(Value::Object(row)) = pins
            .iter_mut()
            .find(|p| p["row"].as_str() == Some(one.row.as_str()))
        else {
            return Err(format!("no row {} in the document", one.row));
        };
        if row.get("default").and_then(Value::as_str) == Some(one.label.as_str()) {
            return Err(format!(
                "{} is the default of row {}; set another default first",
                one.label, one.row
            ));
        }
        let Some(Value::Array(functions)) = row.get_mut("functions") else {
            return Err(format!("row {} has no function {}", one.row, one.label));
        };
        let before = functions.len();
        functions.retain(|f| f["label"].as_str() != Some(one.label.as_str()));
        if functions.len() == before {
            return Err(format!("row {} has no function {}", one.row, one.label));
        }
    }
    Ok(taken.len())
}

/// Add each patch's function to its row: the row must be in the document,
/// the label new to it, and the row below [`MAX_FUNCTIONS`], the bound the
/// document's validation holds every row to. How many were added.
fn add_functions(
    doc: &mut Map<String, Value>,
    patches: Vec<FunctionPatch>,
) -> std::result::Result<usize, String> {
    if patches.len() > MAX_PINOUT_PINS {
        return Err(format!("at most {MAX_PINOUT_PINS} functions a call"));
    }
    let Some(Value::Array(pins)) = doc.get_mut("pins") else {
        return match patches.first() {
            Some(patch) => Err(format!("no row {} in the document", patch.row)),
            None => Ok(0),
        };
    };
    let mut added = 0;
    for patch in patches {
        let Some(Value::Object(row)) = pins
            .iter_mut()
            .find(|p| p["row"].as_str() == Some(patch.row.as_str()))
        else {
            return Err(format!("no row {} in the document", patch.row));
        };
        let Some(label) = patch.function.get("label").and_then(Value::as_str) else {
            return Err(format!(
                "the function added to row {} needs a text label",
                patch.row
            ));
        };
        let functions = row
            .entry("functions")
            .or_insert_with(|| Value::Array(Vec::new()));
        let Value::Array(functions) = functions else {
            return Err(format!("the functions of row {} are not a list", patch.row));
        };
        if functions.iter().any(|f| f["label"].as_str() == Some(label)) {
            return Err(format!(
                "row {} has the function {label} already",
                patch.row
            ));
        }
        if functions.len() >= MAX_FUNCTIONS {
            return Err(format!(
                "row {} lists {MAX_FUNCTIONS} functions, the most a row may list",
                patch.row
            ));
        }
        functions.push(Value::Object(patch.function));
        added += 1;
    }
    Ok(added)
}

/// Set each patch's default on its row: the row must be in the document
/// and the default one of its function labels (exactly, as the preview
/// matches it). How many rows changed.
fn set_defaults(
    doc: &mut Map<String, Value>,
    patches: &[DefaultPatch],
) -> std::result::Result<usize, String> {
    if patches.len() > MAX_PINOUT_PINS {
        return Err(format!("at most {MAX_PINOUT_PINS} defaults"));
    }
    let Some(Value::Array(pins)) = doc.get_mut("pins") else {
        return match patches.first() {
            Some(patch) => Err(format!("no row {} in the document", patch.row)),
            None => Ok(0),
        };
    };
    let mut changed = 0;
    for patch in patches {
        let Some(Value::Object(row)) = pins
            .iter_mut()
            .find(|p| p["row"].as_str() == Some(patch.row.as_str()))
        else {
            return Err(format!("no row {} in the document", patch.row));
        };
        let before = row.get("default").cloned();
        match &patch.default {
            Some(label) => {
                let labels: Vec<&str> = row
                    .get("functions")
                    .and_then(Value::as_array)
                    .map(|fs| fs.iter().filter_map(|f| f["label"].as_str()).collect())
                    .unwrap_or_default();
                if !labels.contains(&label.as_str()) {
                    return Err(format!(
                        "{label} is not a function of row {}; its functions are {}",
                        patch.row,
                        if labels.is_empty() {
                            "none".to_owned()
                        } else {
                            labels.join(", ")
                        }
                    ));
                }
                row.insert("default".into(), Value::String(label.clone()));
            }
            None => {
                row.remove("default");
            }
        }
        if row.get("default") != before.as_ref() {
            changed += 1;
        }
    }
    Ok(changed)
}

/// Upsert `items` into the array `key` of `doc`, matching on `field`.
/// Upsert peripherals by `label`, unioning their `roles` lists by role `label`
/// so later chunks never wipe out role links declared by earlier chunks.
/// Disagreements on peripheral `kind`/`interface` or on the same `(peripheral, role)`
/// return an explicit conflict error.
fn upsert_peripherals(
    doc: &mut Map<String, Value>,
    items: Vec<Map<String, Value>>,
    limit: usize,
) -> std::result::Result<(usize, usize), String> {
    fn non_empty_str<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
        map.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn merge_role(
        peripheral: &str,
        existing: &mut Map<String, Value>,
        incoming: Map<String, Value>,
    ) -> std::result::Result<bool, String> {
        let role_label = incoming
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let old_cap = existing
            .get("capacity")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        let new_cap = incoming
            .get("capacity")
            .and_then(Value::as_u64)
            .unwrap_or(1);
        if old_cap != new_cap {
            return Err(format!(
                "peripheral {peripheral} role {role_label} conflicts on capacity: was {old_cap}, now {new_cap}"
            ));
        }
        let mut changed = false;
        if !existing.contains_key("capacity")
            && let Some(v) = incoming.get("capacity")
        {
            existing.insert("capacity".into(), v.clone());
            changed = true;
        }
        for (k, v) in incoming {
            if k == "label" || k == "capacity" || v.is_null() {
                continue;
            }
            if let Some(s) = v.as_str()
                && s.trim().is_empty()
            {
                continue;
            }
            match existing.get(&k) {
                None | Some(Value::Null) => {
                    existing.insert(k, v);
                    changed = true;
                }
                Some(Value::String(old)) if old.trim().is_empty() => {
                    existing.insert(k, v);
                    changed = true;
                }
                Some(old) if *old == v => {}
                Some(old) => {
                    return Err(format!(
                        "peripheral {peripheral} role {role_label} conflicts on {k}: was {old}, now {v}"
                    ));
                }
            }
        }
        Ok(changed)
    }

    fn merge_roles(
        peripheral: &str,
        existing_roles: &mut Vec<Value>,
        incoming_roles: Vec<Value>,
    ) -> std::result::Result<bool, String> {
        let mut changed = false;
        for role_val in incoming_roles {
            let Value::Object(role_map) = role_val else {
                return Err(format!("peripheral {peripheral} has a non-object role"));
            };
            let Some(role_label) = non_empty_str(&role_map, "label").map(str::to_owned) else {
                return Err(format!(
                    "each role of peripheral {peripheral} needs a text label"
                ));
            };
            match existing_roles.iter_mut().find(|r| {
                r.get("label").and_then(Value::as_str).map(str::trim) == Some(role_label.as_str())
            }) {
                Some(Value::Object(slot)) => {
                    if merge_role(peripheral, slot, role_map)? {
                        changed = true;
                    }
                }
                Some(_) => {
                    return Err(format!("peripheral {peripheral} has a non-object role"));
                }
                None => {
                    existing_roles.push(Value::Object(role_map));
                    changed = true;
                }
            }
        }
        Ok(changed)
    }

    let list = doc
        .entry("peripherals".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(list) = list else {
        return Err("peripherals is not a list".into());
    };
    let (mut added, mut replaced) = (0, 0);
    for mut item in items {
        let Some(id) = non_empty_str(&item, "label").map(str::to_owned) else {
            return Err("each of peripherals needs a text label".into());
        };
        let incoming_roles = match item.remove("roles") {
            Some(Value::Array(roles)) => roles,
            Some(Value::Null) | None => Vec::new(),
            Some(_) => return Err(format!("peripheral {id} roles is not a list")),
        };
        match list
            .iter_mut()
            .find(|x| x.get("label").and_then(Value::as_str).map(str::trim) == Some(id.as_str()))
        {
            Some(Value::Object(slot)) => {
                let mut changed = false;
                for (k, v) in item {
                    if k == "label" || v.is_null() {
                        continue;
                    }
                    if let Some(s) = v.as_str()
                        && s.trim().is_empty()
                    {
                        continue;
                    }
                    match slot.get(&k) {
                        None | Some(Value::Null) => {
                            slot.insert(k, v);
                            changed = true;
                        }
                        Some(Value::String(old)) if old.trim().is_empty() => {
                            slot.insert(k, v);
                            changed = true;
                        }
                        Some(old) if *old == v => {}
                        Some(old) => {
                            return Err(format!(
                                "peripheral {id} conflicts on {k}: was {old}, now {v}"
                            ));
                        }
                    }
                }
                let roles_val = slot
                    .entry("roles".to_owned())
                    .or_insert_with(|| Value::Array(Vec::new()));
                let Value::Array(existing_roles) = roles_val else {
                    return Err(format!("peripheral {id} roles is not a list"));
                };
                if merge_roles(&id, existing_roles, incoming_roles)? {
                    changed = true;
                }
                if changed {
                    replaced += 1;
                }
            }
            Some(_) => return Err("peripherals entry is not an object".into()),
            None => {
                let mut deduped_roles = Vec::new();
                merge_roles(&id, &mut deduped_roles, incoming_roles)?;
                item.insert("roles".into(), Value::Array(deduped_roles));
                list.push(Value::Object(item));
                added += 1;
            }
        }
    }
    if list.len() > limit {
        return Err(format!("a pinout lists at most {limit} peripherals"));
    }
    Ok((added, replaced))
}

fn upsert(
    doc: &mut Map<String, Value>,
    key: &str,
    field: &str,
    items: Vec<Map<String, Value>>,
    limit: usize,
) -> std::result::Result<(usize, usize), String> {
    let list = doc
        .entry(key.to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Value::Array(list) = list else {
        return Err(format!("{key} is not a list"));
    };
    let (mut added, mut replaced) = (0, 0);
    for item in items {
        let Some(id) = item.get(field).and_then(Value::as_str).map(str::to_owned) else {
            return Err(format!("each of {key} needs a text {field}"));
        };
        match list.iter_mut().find(|x| x[field].as_str() == Some(&id)) {
            Some(slot) => {
                *slot = Value::Object(item);
                replaced += 1;
            }
            None => {
                list.push(Value::Object(item));
                added += 1;
            }
        }
    }
    if list.len() > limit {
        return Err(format!("a pinout lists at most {limit} {key}"));
    }
    Ok((added, replaced))
}

fn remove(doc: &mut Map<String, Value>, key: &str, field: &str, ids: &[Value]) -> usize {
    let Some(Value::Array(list)) = doc.get_mut(key) else {
        return 0;
    };
    let before = list.len();
    list.retain(|x| !ids.iter().any(|id| x[field] == *id));
    before - list.len()
}

/// Counts of the working document and, per variant, the pin numbers it
/// does not yet list (when the variant numbers its terminals 1…N).
#[derive(Serialize, JsonSchema)]
struct DocumentSummary {
    has_header: bool,
    pins: usize,
    peripherals: usize,
    rules: usize,
    variants: BTreeMap<String, VariantSummary>,
}

#[derive(Serialize, JsonSchema)]
struct VariantSummary {
    terminal_count: u64,
    numbered: usize,
    missing: String,
    repeated: Vec<String>,
}

fn document_summary(doc: &Map<String, Value>) -> DocumentSummary {
    let count = |key: &str| doc.get(key).and_then(Value::as_array).map_or(0, Vec::len);
    let pins = doc
        .get("pins")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut variants = BTreeMap::new();
    for v in doc
        .get("variants")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = v["name"].as_str() else {
            continue;
        };
        let total = v["terminal_count"].as_u64().unwrap_or(0);
        let mut listed: BTreeMap<String, usize> = BTreeMap::new();
        for p in &pins {
            // One number, or every number of a terminal on several pads.
            let numbers: Vec<&str> = match &p["number"][name] {
                Value::String(n) => vec![n.as_str()],
                Value::Array(list) => list.iter().filter_map(Value::as_str).collect(),
                _ => Vec::new(),
            };
            for n in numbers {
                *listed.entry(n.to_owned()).or_default() += 1;
            }
        }
        let missing: Vec<u64> = (1..=total.min(MAX_PINOUT_PINS as u64))
            .filter(|n| !listed.contains_key(&n.to_string()))
            .collect();
        let repeated = listed
            .iter()
            .filter(|(_, c)| **c > 1)
            .map(|(n, _)| n.clone())
            .collect();
        variants.insert(
            name.to_owned(),
            VariantSummary {
                terminal_count: total,
                numbered: listed.len(),
                missing: ranges(&missing),
                repeated,
            },
        );
    }
    DocumentSummary {
        has_header: doc.contains_key("format")
            && doc.contains_key("device")
            && doc.contains_key("variants"),
        pins: pins.len(),
        peripherals: count("peripherals"),
        rules: count("rules"),
        variants,
    }
}

/// "1-5, 9, 12-14".
fn ranges(numbers: &[u64]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut it = numbers.iter().copied().peekable();
    while let Some(start) = it.next() {
        let mut end = start;
        while it.peek() == Some(&(end + 1)) {
            end += 1;
            it.next();
        }
        out.push(if start == end {
            start.to_string()
        } else {
            format!("{start}-{end}")
        });
    }
    out.join(", ")
}

/// The target, base and document `assist.pinout_apply` imports: the last
/// preview's, refusing a working document changed since or another base.
fn apply_inputs(
    working: &Working,
    params: &WorkingApplyParams,
) -> std::result::Result<(Value, Value, Value), String> {
    let Some((target, base, document)) = &working.previewed else {
        return Err("preview the working document first (assist.pinout_preview)".into());
    };
    if *document != Value::Object(working.pinout.clone()) {
        return Err("the working document changed since the last preview; preview it again".into());
    }
    let given = params.base.clone().unwrap_or(Value::Null);
    // The plan writes its base as a decimal string; a caller may copy it
    // as text or as an exact integer.
    let token = |value: &Value| match value {
        Value::String(text) => text.trim().parse::<u64>().ok(),
        other => other.as_u64(),
    };
    let same = given.is_null() || (token(&given).is_some() && token(&given) == token(base));
    if !same {
        let float = if given.is_f64() {
            " (it arrived as a rounded number: an integer this long loses digits as a float)"
        } else {
            ""
        };
        return Err(format!(
            "base {given} is not the last preview's base {base}{float}. Leave base out to apply exactly what was last previewed"
        ));
    }
    let target = match &params.target {
        Some(target) => serde_json::to_value(target).map_err(|e| e.to_string())?,
        None => target.clone(),
    };
    Ok((target, base.clone(), document.clone()))
}

/// A lent workflow as `assist.workflows` lists it.
fn summarise(listed: &Listed) -> WorkflowSummary {
    match &listed.loaded {
        Some(loaded) => {
            let w = &loaded.workflow;
            WorkflowSummary {
                id: w.id.clone(),
                version: w.version.clone(),
                title: w.title.clone(),
                summary: w.summary.clone(),
                intents: w.intents.clone(),
                source: listed.source,
                inputs: w
                    .inputs
                    .iter()
                    .map(|(name, input)| crate::workflow::entries::InputSummary {
                        name: name.clone(),
                        ty: input.ty,
                        title: input.title.clone(),
                        help: input.help.clone(),
                        optional: input.optional,
                    })
                    .collect(),
                why_not: listed.why_not.clone(),
            }
        }
        None => WorkflowSummary {
            id: listed.id.clone(),
            version: String::new(),
            title: listed.id.clone(),
            summary: String::new(),
            intents: Vec::new(),
            source: listed.source,
            inputs: Vec::new(),
            why_not: listed.why_not.clone(),
        },
    }
}

/// A pinout plan without per-object detail: change counts (the changes
/// themselves when few), findings and review items without object lists,
/// and the rule checks.
pub fn compact_plan(plan: &Value) -> Value {
    let changes = plan["changes"].as_array().cloned().unwrap_or_default();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for c in &changes {
        let key = format!(
            "{} {}",
            c["object"].as_str().unwrap_or("?"),
            c["kind"].as_str().unwrap_or("?")
        );
        *counts.entry(key).or_default() += 1;
    }
    let findings: Vec<Value> = plan["findings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| json!({"code": f["code"], "message": f["message"], "blocks": f["blocks"]}))
        .collect();
    let review = plan["review"].as_array().cloned().unwrap_or_default();
    let mut out = json!({
        "base": plan["base"],
        "change_counts": counts,
        "findings": findings.iter().take(MAX_PLAN_ITEMS).collect::<Vec<_>>(),
        "review": review.iter().take(MAX_PLAN_ITEMS).collect::<Vec<_>>(),
        "rules": plan["rules"].as_array().cloned().unwrap_or_default(),
    });
    if changes.len() <= MAX_PLAN_ITEMS {
        out["changes"] = Value::Array(
            changes
                .iter()
                .map(|c| json!({"kind": c["kind"], "object": c["object"], "row": c["row"], "summary": c["summary"]}))
                .collect(),
        );
    }
    for (key, n) in [("findings", findings.len()), ("review", review.len())] {
        if n > MAX_PLAN_ITEMS {
            out[format!("{key}_not_listed")] = json!(n - MAX_PLAN_ITEMS);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A module's pin table prints one GND row for 32 pads: a list with
    /// ranges in "~" or "-". Each is a number of the one row; a range that
    /// does not read is refused with its words.
    #[test]
    fn a_rows_printed_numbers_expand_lists_and_ranges() {
        let gnd = expand_numbers("1, 2, 26, 47, 48, 72~90, 92~99");
        let mut expected: Vec<String> = ["1", "2", "26", "47", "48"].map(String::from).to_vec();
        expected.extend((72..=90).map(|n| n.to_string()));
        expected.extend((92..=99).map(|n| n.to_string()));
        assert_eq!(gnd, Ok(expected));
        assert_eq!(
            expand_numbers("A1-A4; B2"),
            Ok(["A1", "A2", "A3", "A4", "B2"].map(String::from).to_vec())
        );
        // One number stays one, a dash in a name included.
        assert_eq!(expand_numbers("12"), Ok(vec!["12".to_owned()]));
        assert_eq!(expand_numbers("EP-1"), Ok(vec!["EP-1".to_owned()]));
        // Malformed ranges, each named.
        for bad in ["72~", "90~72", "A1~B4", "~5"] {
            let why = expand_numbers(&format!("1, {bad}"))
                .err()
                .unwrap_or_default();
            assert!(why.contains(&format!("\"{bad}\"")), "{bad}: {why}");
        }
        assert!(expand_numbers("1~1000").is_err());
    }

    #[test]
    fn page_lists_read_ranges_and_refuse_nonsense() {
        assert_eq!(page_list("1, 3-5, 4"), Ok(vec![1, 3, 4, 5]));
        assert!(page_list("5-3").is_err());
        assert!(page_list("0").is_err());
        assert!(page_list("a").is_err());
        assert!(page_list("1-100000").is_err());
    }

    #[test]
    fn an_outline_keeps_each_pages_first_lines_without_running_headers() {
        let mut text = String::new();
        for n in 1..=6 {
            text.push_str(&format!(
                "=== page {n} ===\nTLV757P SBVS320C – REVISED MAY 2020\n\nHeading {n}\n{}\nwww.example.com\n",
                format!("body text {n} ").repeat(60)
            ));
        }
        let got = outline(&text);
        assert_eq!(got.lines().count(), 6, "{got}");
        assert!(got.starts_with("1: Heading 1 | body text"), "{got}");
        assert!(got.contains("\n6: Heading 6 | "), "{got}");
        assert!(
            !got.contains("SBVS320C") && !got.contains("example.com"),
            "{got}"
        );
        for line in got.lines() {
            assert!(line.len() < OUTLINE_PAGE_CHARS + 16, "{line}");
        }
        assert_eq!(
            outline("=== page 1 ===\n\n=== page 2 ===\nPin Configuration\n"),
            "1: (no text: a drawing or a blank page)\n2: Pin Configuration\n"
        );
    }

    #[test]
    fn missing_numbers_are_listed_as_ranges() {
        assert_eq!(ranges(&[1, 2, 3, 5, 7, 8]), "1-3, 5, 7-8");
        assert_eq!(ranges(&[]), "");
    }

    #[test]
    fn build_board_step_result_rejects_empty_schematic_and_off_board_locks() -> Result<()> {
        use crate::workflow::{Output, OutputField, ValueType};
        use sparksmith_core::Engine;
        use sparksmith_core::format::{EditorFile, FILE_VERSION};
        use sparksmith_core::library::Drafts;
        use std::collections::BTreeMap;

        let mut fields = BTreeMap::new();
        fields.insert(
            "summary".into(),
            OutputField {
                ty: ValueType::Text,
                optional: false,
                help: "one line".into(),
            },
        );
        let output = Output {
            help: "step".into(),
            fields,
            example: None,
        };

        let mut session = Session::new(sparksmith_core::Engine::default());
        session.open_step(Some(OpenStep {
            step: "schematic_and_erc".into(),
            output: output.clone(),
        }));
        let reply = session.step_result(StepResultParams {
            step: "schematic_and_erc".into(),
            result: json!({"summary": "done"}),
        })?;
        assert_eq!(reply["accepted"], json!(false), "{reply}");
        assert!(
            reply["problems"][0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("0 component instances"),
            "{reply}"
        );

        let demo = Engine::demo()?;

        // Lock a placement far outside the board outline and verify both
        // floorplan_anchor_lock and placement_picker refuse it cleanly.
        let mut project = demo.project().clone();
        let off_board_inst = project.placements[0].instance;
        let off_board_desig = project
            .instances
            .iter()
            .find(|i| i.id == off_board_inst)
            .map(|i| i.designator.clone())
            .unwrap_or_default();
        assert!(!off_board_desig.is_empty());
        project.placements[0].position =
            sparksmith_core::units::PointNm::from_mm_f64_rounded([500.0, -500.0])
                .unwrap_or_default();
        project.placements[0].locked = true;
        let mut session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project,
            drafts: Drafts::default(),
        })?);
        for step in ["floorplan_anchor_lock", "placement_picker"] {
            session.open_step(Some(OpenStep {
                step: step.into(),
                output: output.clone(),
            }));
            let reply = session.step_result(StepResultParams {
                step: step.into(),
                result: json!({"summary": "done"}),
            })?;
            assert_eq!(reply["accepted"], json!(false), "{step}: {reply}");
            assert!(
                reply["problems"][0]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains(&off_board_desig),
                "{step}: {reply}"
            );
        }

        // With all demo parts on the board and tracks cleared:
        // placement_picker passes, autoroute_repair refuses until tracks exist.
        let mut project = demo.project().clone();
        let center =
            sparksmith_core::units::PointNm::from_mm_f64_rounded(project.board().bounds().center())
                .unwrap_or_default();
        for p in &mut project.placements {
            p.position = center;
        }
        project.tracks.clear();
        assert!(!project.nets.is_empty());
        let mut session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project,
            drafts: Drafts::default(),
        })?);
        session.open_step(Some(OpenStep {
            step: "placement_picker".into(),
            output: output.clone(),
        }));
        let placed_ok = session.step_result(StepResultParams {
            step: "placement_picker".into(),
            result: json!({"summary": "placed"}),
        })?;
        assert_eq!(placed_ok["accepted"], json!(true), "{placed_ok}");

        session.open_step(Some(OpenStep {
            step: "autoroute_repair".into(),
            output,
        }));
        let unrouted = session.step_result(StepResultParams {
            step: "autoroute_repair".into(),
            result: json!({"summary": "routed"}),
        })?;
        assert_eq!(unrouted["accepted"], json!(false), "{unrouted}");
        assert!(
            unrouted["problems"][0]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("0 routed copper tracks"),
            "{unrouted}"
        );
        Ok(())
    }

    #[test]
    fn placement_picker_refuses_partial_placement_and_accepts_full_placement() -> Result<()> {
        use crate::workflow::{Output, OutputField, ValueType};
        use sparksmith_core::Engine;
        use sparksmith_core::format::{EditorFile, FILE_VERSION};
        use sparksmith_core::library::Drafts;
        use std::collections::BTreeMap;

        let mut fields = BTreeMap::new();
        fields.insert(
            "summary".into(),
            OutputField {
                ty: ValueType::Text,
                optional: false,
                help: "one line".into(),
            },
        );
        let output = Output {
            help: "step".into(),
            fields,
            example: None,
        };

        let demo = Engine::demo()?;
        assert!(
            demo.project().placements.len() >= 2,
            "demo project must have at least 2 board-placeable components"
        );

        // Remove all placements except the first one (partial placement).
        let mut partial = demo.project().clone();
        let unplaced_inst = partial.placements[1].instance;
        let unplaced_desig = partial
            .instances
            .iter()
            .find(|i| i.id == unplaced_inst)
            .map(|i| i.designator.clone())
            .unwrap_or_default();
        partial.placements.truncate(1);
        partial.placements[0].locked = true;

        let mut session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: partial,
            drafts: Drafts::default(),
        })?);
        session.open_step(Some(OpenStep {
            step: "placement_picker".into(),
            output: output.clone(),
        }));
        let refused = session.step_result(StepResultParams {
            step: "placement_picker".into(),
            result: json!({"summary": "partial"}),
        })?;
        assert_eq!(refused["accepted"], json!(false), "{refused}");
        let msg = refused["problems"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            msg.contains("still unplaced")
                && msg.contains(&unplaced_desig)
                && msg.contains("plan.apply_option"),
            "{refused}"
        );

        // With all board-placeable parts placed cleanly on the board, it passes.
        let mut full = Session::new(demo);
        full.open_step(Some(OpenStep {
            step: "placement_picker".into(),
            output,
        }));
        let accepted = full.step_result(StepResultParams {
            step: "placement_picker".into(),
            result: json!({"summary": "all placed"}),
        })?;
        assert_eq!(accepted["accepted"], json!(true), "{accepted}");
        Ok(())
    }

    #[test]
    fn floorplan_anchor_lock_refuses_overlapping_and_pad_outside_outline_anchors() -> Result<()> {
        use crate::workflow::{Output, OutputField, ValueType};
        use sparksmith_core::Engine;
        use sparksmith_core::format::{EditorFile, FILE_VERSION};
        use sparksmith_core::library::Drafts;
        use std::collections::BTreeMap;

        let mut fields = BTreeMap::new();
        fields.insert(
            "summary".into(),
            OutputField {
                ty: ValueType::Text,
                optional: false,
                help: "one line".into(),
            },
        );
        let output = Output {
            help: "step".into(),
            fields,
            example: None,
        };

        let demo = Engine::demo()?;
        assert!(demo.project().placements.len() >= 2);

        // 1. Overlapping locked anchors at the exact same on-board center.
        let mut overlap_project = demo.project().clone();
        overlap_project.tracks.clear();
        let center = sparksmith_core::units::PointNm::from_mm_f64_rounded(
            overlap_project.board().bounds().center(),
        )
        .unwrap_or_default();
        overlap_project.placements[0].position = center;
        overlap_project.placements[0].locked = true;
        overlap_project.placements[1].position = center;
        overlap_project.placements[1].locked = true;
        let mut session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: overlap_project,
            drafts: Drafts::default(),
        })?);
        session.open_step(Some(OpenStep {
            step: "floorplan_anchor_lock".into(),
            output: output.clone(),
        }));
        let overlap_reply = session.step_result(StepResultParams {
            step: "floorplan_anchor_lock".into(),
            result: json!({"summary": "anchors locked"}),
        })?;
        assert_eq!(overlap_reply["accepted"], json!(false), "{overlap_reply}");
        let overlap_msg = overlap_reply["problems"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            overlap_msg.contains("board.courtyard_overlap")
                || overlap_msg.contains("board.overlap")
                || overlap_msg.contains("board.clearance"),
            "{overlap_reply}"
        );

        // 2. Locked anchor whose center is inside the board outline (passes
        //    center-only check) but sits flush at the edge so a pad overhangs
        //    outside the board outline (`board.outside_outline`).
        let mut edge_project = demo.project().clone();
        edge_project.tracks.clear();
        let bounds = edge_project.board().bounds();
        edge_project.placements[0].position =
            sparksmith_core::units::PointNm::from_mm_f64_rounded([
                bounds.max[0] - 0.1,
                bounds.center()[1],
            ])
            .unwrap_or_default();
        edge_project.placements[0].locked = true;
        let edge_desig = edge_project
            .instances
            .iter()
            .find(|i| i.id == edge_project.placements[0].instance)
            .map(|i| i.designator.clone())
            .unwrap_or_default();
        let mut edge_session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: edge_project,
            drafts: Drafts::default(),
        })?);
        edge_session.open_step(Some(OpenStep {
            step: "floorplan_anchor_lock".into(),
            output: output.clone(),
        }));
        let edge_reply = edge_session.step_result(StepResultParams {
            step: "floorplan_anchor_lock".into(),
            result: json!({"summary": "edge anchor"}),
        })?;
        assert_eq!(edge_reply["accepted"], json!(false), "{edge_reply}");
        let edge_msg = edge_reply["problems"][0]["message"]
            .as_str()
            .unwrap_or_default();
        assert!(
            edge_msg.contains("board.outside_outline") && edge_msg.contains(&edge_desig),
            "{edge_reply}"
        );

        // 3. Cleanly separated on-board locked anchor passes.
        let mut clean_project = demo.project().clone();
        clean_project.placements[0].locked = true;
        let mut clean_session = Session::new(Engine::from_file(EditorFile {
            version: FILE_VERSION,
            project: clean_project,
            drafts: Drafts::default(),
        })?);
        clean_session.open_step(Some(OpenStep {
            step: "floorplan_anchor_lock".into(),
            output,
        }));
        let clean_reply = clean_session.step_result(StepResultParams {
            step: "floorplan_anchor_lock".into(),
            result: json!({"summary": "clean anchor"}),
        })?;
        assert_eq!(clean_reply["accepted"], json!(true), "{clean_reply}");
        Ok(())
    }

    #[test]
    fn pinout_edit_unions_peripheral_roles_across_chunks_and_rejects_conflicts()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut session = Session::new(sparksmith_core::Engine::default());
        // Chunk 1 adds UART0 with RTS and CTS.
        let first = session.pinout_edit(serde_json::from_value(json!({
            "doc": { "new": true },
            "header": {
                "format": 1,
                "device": { "name": "GEN-MCU", "reference": { "title": "GEN-MCU DS" } },
                "variants": [{ "name": "QFN-16", "terminal_count": 2 }],
                "peripherals": [{
                    "label": "UART0",
                    "kind": "uart",
                    "interface": "uart",
                    "roles": [
                        { "label": "RTS", "capacity": 1, "signal": "U0RTS", "interface_role": "rts" },
                        { "label": "CTS", "capacity": 1, "signal": "U0CTS", "interface_role": "cts" }
                    ]
                }]
            },
            "pins": {
                "upsert": [{
                    "row": "r1",
                    "number": { "QFN-16": "1" },
                    "name": "P1",
                    "class": "electrical",
                    "functions": [{
                        "label": "U0RTS",
                        "direction": "output",
                        "signal": "digital",
                        "drive": "push_pull",
                        "peripheral": "UART0",
                        "role": "RTS"
                    }]
                }]
            }
        }))?)?;
        let handle = first["handle"]
            .as_str()
            .ok_or("missing pinout handle")?
            .to_string();

        // Chunk 2 sends UART0 again with ONLY RX and TX (simulating later chunk extraction).
        let _second = session.pinout_edit(serde_json::from_value(json!({
            "doc": { "handle": handle },
            "header": {
                "peripherals": [{
                    "label": "UART0",
                    "kind": "uart",
                    "roles": [
                        { "label": "RX", "capacity": 1, "signal": "U0RXD", "interface_role": "rx" },
                        { "label": "TX", "capacity": 1, "signal": "U0TXD", "interface_role": "tx" }
                    ]
                }]
            },
            "pins": {
                "upsert": [{
                    "row": "r2",
                    "number": { "QFN-16": "2" },
                    "name": "P2",
                    "class": "electrical",
                    "functions": [{
                        "label": "U0TXD",
                        "direction": "output",
                        "signal": "digital",
                        "drive": "push_pull",
                        "peripheral": "UART0",
                        "role": "TX"
                    }]
                }]
            }
        }))?)?;

        let doc = &session
            .assist
            .working
            .get(&handle)
            .ok_or("missing pinout doc")?
            .pinout;
        let uart = doc["peripherals"]
            .as_array()
            .and_then(|arr| arr.iter().find(|p| p["label"] == "UART0"))
            .ok_or("missing UART0")?;
        let roles: Vec<&str> = uart["roles"]
            .as_array()
            .ok_or("missing UART0 roles")?
            .iter()
            .filter_map(|r| r["label"].as_str())
            .collect();
        assert_eq!(
            roles,
            vec!["RTS", "CTS", "RX", "TX"],
            "must union roles across chunks"
        );
        assert_eq!(
            uart["interface"],
            json!("uart"),
            "must preserve earlier interface"
        );

        // Chunk 3 sends a conflicting role definition for UART0.RTS -> explicit conflict error!
        let conflict = session.pinout_edit(serde_json::from_value(json!({
            "doc": { "handle": handle },
            "header": {
                "peripherals": [{
                    "label": "UART0",
                    "kind": "uart",
                    "roles": [
                        { "label": "RTS", "capacity": 2, "signal": "U0RTS" }
                    ]
                }]
            }
        }))?);
        assert!(
            conflict.is_err(),
            "conflicting peripheral role capacity must be rejected"
        );
        Ok(())
    }

    #[test]
    fn renamed_rows_normalizes_unicode_dashes() {
        let mut doc = Map::new();
        doc.insert(
            "pins".into(),
            json!([
                { "row": "r1", "name": "1D-" },
                { "row": "r2", "name": "2D\u{2014}" },
                { "row": "r3", "name": "3D\u{2212}" },
                { "row": "r26", "name": "IO26" }
            ]),
        );
        let pin = |row: &str, name: &str| {
            let mut m = Map::new();
            m.insert("row".into(), json!(row));
            m.insert("name".into(), json!(name));
            m
        };
        let updates = vec![
            pin("r1", "1D\u{2013}"),
            pin("r2", "2D-"),
            pin("r3", "3D-"),
            pin("r26", "GND"),
        ];
        assert_eq!(renamed_rows(&doc, &updates), vec!["r26: IO26, now GND"]);
    }

    #[test]
    fn printed_numbers_refuses_grouped_nc_and_reserved_allows_electrical_and_single_hyphenated()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut gnd = serde_json::from_value::<Map<String, Value>>(json!({
            "row": "gnd",
            "class": "electrical",
            "number": { "QFN-16": "1, 2, 5~7" }
        }))?;
        assert!(printed_numbers(&mut gnd).is_ok());
        assert_eq!(gnd["number"]["QFN-16"], json!(["1", "2", "5", "6", "7"]));

        // Single hyphenated designations stay length 1 and pass for both electrical and NC/reserved.
        for (class, num) in [
            ("electrical", "EP-1"),
            ("device_nc", "NC-1"),
            ("reserved", "EP-1"),
        ] {
            let mut single = serde_json::from_value::<Map<String, Value>>(json!({
                "row": "r1",
                "class": class,
                "number": { "QFN-16": num }
            }))?;
            assert!(
                printed_numbers(&mut single).is_ok(),
                "single hyphenated {num} for {class} must pass"
            );
            assert_eq!(single["number"]["QFN-16"], json!(num));
        }

        // Grouped device_nc and reserved (both string list/range and array) must be refused.
        for (class, num) in [
            ("device_nc", json!("3, 4")),
            ("device_nc", json!("3~5")),
            ("device_nc", json!(["3", "4"])),
            ("reserved", json!("6, 7")),
            ("reserved", json!("6-8")),
            ("reserved", json!(["6", "7"])),
        ] {
            let mut grouped = serde_json::from_value::<Map<String, Value>>(json!({
                "row": "nc_grp",
                "class": class,
                "number": { "QFN-16": num }
            }))?;
            let err = printed_numbers(&mut grouped);
            assert!(
                err.as_ref()
                    .is_err_and(|m| m.contains(class) && m.contains("own row")),
                "expected refusal for grouped {class} {num}, got {err:?}"
            );
        }
        Ok(())
    }
}
