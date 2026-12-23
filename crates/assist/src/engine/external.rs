//! Universal external-agent inverted workflow step-driver.
//!
//! Drives any Sparksmith WASM workflow (`part-design`, `kicad-import`,
//! `step-fixture`, or future bundles) without an internal HTTP model backend:
//! deterministic front-door calls, document extraction, schema checks, ledger
//! updates, and checkpoints run synchronously, while every model prompt,
//! decision, and declarative item card yields a typed [`StepOutcome`] for the
//! calling agent to answer using its own tokens.
use super::bench::{ITEM_LAYOUTS, STALL_AFTER, layout_primary_action};
use super::bundle::{Bundle, Harness};
use super::drive::EVENT_OVERHEAD;
use super::host::{
    Projects, add_project_documents, collect_projects, envelope, fill, label, prepare_files,
    refused,
};
use super::run::{Open, Run};
use super::store::LEDGER;
use super::view;
use crate::desk::{self, Desk};
use crate::documents::{self, PageRenderer, PageStore};
use crate::model::Capabilities;
use crate::settings::PluginLimits;
use crate::workflow::items::{Action, Column, ItemAnswer, ItemLayout, Part};
use crate::workflow::{self, HostCatalog, Output};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sparksmith_automation::Grant;
use sparksmith_automation::session::assist::{Documents, WorkflowDriver};
use sparksmith_automation::workflow::entries::{
    WorkflowStartParams, WorkflowStatusParams, WorkflowSubmitParams,
};
use sparksmith_generator_abi::step::{
    Decision, Event, Host as HostFacts, Outcome, Refusal, Request, Status, Usage, Waits, limits,
};
use sparksmith_generators::{Limits, WasmiRuntime};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Persisted driver metadata inside a run directory.
pub const DRIVER_FILE: &str = "driver.json";
/// Persisted WASM engine state inside a run directory.
pub const RUN_FILE: &str = super::host::RUN_FILE;
/// Appended JSON-lines step record inside a run directory.
pub const RECORD_FILE: &str = super::host::RECORD_FILE;
/// Subdirectory holding PNG images extracted from model context blobs.
pub const IMAGES_DIR: &str = "images";

static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);

fn external_capabilities(vision: bool) -> Capabilities {
    Capabilities {
        tool_calling: true,
        vision,
        caching: false,
        adaptive_thinking: false,
        server_fallback: false,
        context_tokens: 200_000,
    }
}

fn fresh_run_id(workflow_id: &str) -> String {
    let seq = NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    format!("{workflow_id}-{pid}-{seq}-{:x}", nanos & 0xffff_ffff)
}

/// Summary counts of decisions in the run's ledger.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerCounts {
    pub settled: usize,
    pub open: usize,
    pub total: usize,
}

impl LedgerCounts {
    pub fn of(ledger: &super::store::Ledger) -> Self {
        let total = ledger.decisions().len();
        let settled = ledger
            .decisions()
            .iter()
            .filter(|d| d.status == Status::Settled)
            .count();
        Self {
            settled,
            open: total.saturating_sub(settled),
            total,
        }
    }
}

/// The state an external workflow driver yields or ends in.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StepOutcome {
    /// The workflow requires a model response conforming to `schema`.
    NeedsModel {
        run_id: String,
        request_id: u32,
        workflow_id: String,
        step: u64,
        prompt_name: String,
        schema_name: String,
        prompt: String,
        schema: Value,
        context: Vec<Value>,
        image_paths: Vec<String>,
        tools: Vec<String>,
        samples: u32,
        values: Value,
    },
    /// The workflow requires a choice on a decision card.
    NeedsDecision {
        run_id: String,
        request_id: u32,
        workflow_id: String,
        step: u64,
        decision: Decision,
        recommended: String,
        expected_submit: Value,
    },
    /// The workflow requires an action (and optional edits) on a declarative item card.
    NeedsItem {
        run_id: String,
        request_id: u32,
        workflow_id: String,
        step: u64,
        layout: String,
        waits: Waits,
        place: String,
        title: Option<String>,
        summary: Option<String>,
        data: Value,
        layout_spec: Value,
        recommended_action: Option<String>,
        expected_submit: Value,
    },
    /// The workflow reached a terminal `Done` request.
    Done {
        run_id: String,
        workflow_id: String,
        outcome: Outcome,
        summary: String,
        result: Value,
        steps: u64,
        ledger_counts: LedgerCounts,
    },
    /// The workflow failed due to a host error or wire violation.
    Failed { run_id: String, error: String },
}

/// Input submitted by an external agent to resume a yielded workflow step.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubmitAnswer {
    /// Single JSON answer for a `NeedsModel` yield (`samples == 1`, or with `broadcast: true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<Value>,
    /// Multiple JSON answers for a `NeedsModel` yield.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Vec<Value>>,
    /// Broadcast a single `answer` across all requested samples when `samples > 1`.
    #[serde(default)]
    pub broadcast: bool,
    /// Explicit refusal when the external agent cannot answer a `NeedsModel` yield.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<Refusal>,
    /// Action id for `NeedsItem` or `NeedsDecision` (`"choose"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    /// Answer values (`ItemAnswer` for `NeedsItem`, or `{"value": "..."}` for `NeedsDecision`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Value>,
    /// Shorthand candidate value for `NeedsDecision`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Accept the recommended decision value or primary item action.
    #[serde(default)]
    pub accept_recommended: bool,
    /// Who submitted this answer (`"agent"` or `"person"`). Defaults to
    /// `"agent"` for external/CLI/MCP workflow runs so headless runs never
    /// claim human sign-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
}

impl From<WorkflowSubmitParams> for SubmitAnswer {
    fn from(params: WorkflowSubmitParams) -> Self {
        Self {
            answer: params.answer,
            answers: params.answers,
            broadcast: params.broadcast,
            refusal: params.refusal.map(|r| Refusal {
                code: r.code,
                message: r.message,
            }),
            action: params.action,
            values: params.values,
            value: params.value,
            accept_recommended: params.accept_recommended,
            actor: params.actor,
        }
    }
}

/// Configuration for starting an [`ExternalDriver`] run.
#[derive(Clone, Debug)]
pub struct ExternalStart {
    pub bundle: Bundle,
    pub inputs: Map<String, Value>,
    pub harness: Option<String>,
    pub project_path: Option<PathBuf>,
    pub run_dir: Option<PathBuf>,
    pub images_dir: Option<PathBuf>,
    pub accept_recommended: bool,
    pub via: String,
    pub vision: bool,
    pub limits: PluginLimits,
}

impl ExternalStart {
    pub fn new(bundle: Bundle, inputs: Map<String, Value>) -> Self {
        Self {
            bundle,
            inputs,
            harness: None,
            project_path: None,
            run_dir: None,
            images_dir: None,
            accept_recommended: false,
            via: String::new(),
            vision: true,
            limits: PluginLimits::default(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ShownItemSnapshot {
    id: u32,
    layout: String,
    data: Value,
    waits: Waits,
    place: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct ShownDecisionSnapshot {
    id: u32,
    decision: Decision,
    recommended: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct PendingModel {
    request_id: u32,
    prompt_name: String,
    schema_name: String,
    samples: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PendingYield {
    Model(PendingModel),
    Decision { request_id: u32 },
    Item { request_id: u32 },
}

/// Persisted snapshot written to `driver.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct DriverState {
    run_id: String,
    workflow_id: String,
    workflow_version: String,
    bundle_digest: String,
    module_sha256: String,
    harness: String,
    harness_digest: String,
    project_path: Option<String>,
    inputs: Map<String, Value>,
    attached_files: Vec<String>,
    /// Pinned PDF SHA-256 and verified `page-map.json` provenance for every
    /// attached datasheet, re-verified before reopen/submit advances the run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pinned_documents: Vec<documents::PinnedDocument>,
    accept_recommended: bool,
    vision: bool,
    label: String,
    revision: Option<u64>,
    #[serde(default)]
    working_pinouts: Value,
    #[serde(default)]
    project_sha256: Option<String>,
    queue: VecDeque<Request>,
    shown_items: BTreeMap<u32, ShownItemSnapshot>,
    shown_decisions: BTreeMap<u32, ShownDecisionSnapshot>,
    pending: Option<PendingYield>,
    outcome: StepOutcome,
    #[serde(default)]
    stall_counts: BTreeMap<String, usize>,
}

/// Inverted, workflow-agnostic step driver for external LLM agents.
pub struct ExternalDriver {
    bundle: Bundle,
    run: Run,
    state: DriverState,
    run_dir: Option<PathBuf>,
    images_dir: Option<PathBuf>,
    pages: Option<PageStore>,
    renderer: Option<PageRenderer>,
    projects: Vec<(String, PathBuf)>,
    turn: Option<String>,
    written_rows: usize,
    /// Signed offset translating the live reopened `Engine::revision()` back to
    /// the monotonically consistent logical revision seen by the WASM plugin
    /// across CLI `workflow submit` restarts (handles both `saved > live` and
    /// `saved < live`, e.g. `0` on a brand-new project reopened at `1`).
    revision_offset: i64,
    /// True when the on-disk `.sparksmith` file changed externally between CLI
    /// `submit` calls so the next delivered event emits `Event::Changed`.
    external_change_pending: bool,
}

/// Metadata persisted in `driver.json`, readable without loading the WASM bundle.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedRunInfo {
    pub run_id: String,
    pub workflow_id: String,
    pub harness: String,
    pub project_path: Option<String>,
    pub outcome: StepOutcome,
}

impl ExternalDriver {
    /// Read basic info (workflow id, harness, project path, current outcome) from `run_dir`.
    pub fn inspect_dir(run_dir: &Path) -> Result<SavedRunInfo, String> {
        let state: DriverState = read_json(&run_dir.join(DRIVER_FILE))?;
        Ok(SavedRunInfo {
            run_id: state.run_id,
            workflow_id: state.workflow_id,
            harness: state.harness,
            project_path: state.project_path,
            outcome: state.outcome,
        })
    }

    /// Start a new external workflow run and advance synchronously until the first
    /// yield (`NeedsModel`, `NeedsDecision`, `NeedsItem`) or terminal state (`Done`, `Failed`).
    pub fn start(
        config: ExternalStart,
        desk: &mut dyn Desk,
        grant: &Grant,
    ) -> Result<Self, String> {
        let workflow = &config.bundle.loaded.workflow;
        let why_not = workflow.availability(&HostCatalog);
        if !why_not.is_empty() {
            return Err(format!(
                "workflow {} cannot run here: {}",
                workflow.id,
                why_not.join("; ")
            ));
        }
        for (name, value) in &config.inputs {
            let input = workflow
                .input(name)
                .ok_or_else(|| format!("workflow {} has no input {name}", workflow.id))?;
            input
                .check_value(value)
                .map_err(|why| format!("input {name}: {why}"))?;
        }
        let chosen = config
            .bundle
            .choose("external-agent", config.harness.as_deref())?;
        let harness = chosen.harness;
        let policies = harness
            .policies
            .canonical()
            .map_err(|why| format!("harness {}: {why}", harness.file.name))?;

        let runtime = WasmiRuntime::new(Limits::DEFAULT);
        let module = runtime
            .load(&config.bundle.module)
            .map_err(|failure| failure.to_string())?;
        module
            .describe_harness()
            .map_err(|failure| failure.to_string())?;

        if let Some(dir) = &config.run_dir {
            std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        let images_dir = config
            .images_dir
            .or_else(|| config.run_dir.as_ref().map(|d| d.join(IMAGES_DIR)));

        let mut run = Run::new();
        run.set_limits(config.limits);

        let raw_inputs = config.inputs.clone();
        let mut resolved_inputs = config.inputs;
        add_project_documents(workflow, &mut resolved_inputs);

        let capabilities = external_capabilities(config.vision);
        let attached = prepare_files(
            workflow,
            &mut resolved_inputs,
            Some(&mut run.blobs),
            &capabilities,
        )?;
        let attached_files: Vec<String> = attached
            .documents
            .iter()
            .map(|(_, path)| path.clone())
            .collect();
        let pinned_documents =
            documents::pin_documents(&attached.documents, attached.pages.as_ref());
        let projects = collect_projects(workflow, &mut resolved_inputs)?;
        let renderer = attached.pages.as_ref().map(PageStore::renderer);
        let pages = attached.pages;

        let run_id = fresh_run_id(&workflow.id);
        let initial_label = label(&config.bundle, &raw_inputs);
        let revision = desk::with(desk, |session| {
            session.ensure_generators();
            session.engine().revision()
        });

        let state = DriverState {
            run_id: run_id.clone(),
            workflow_id: workflow.id.clone(),
            workflow_version: workflow.version.clone(),
            bundle_digest: config.bundle.loaded.digest.clone(),
            module_sha256: config.bundle.module_sha256().to_owned(),
            harness: harness.file.name.clone(),
            harness_digest: harness.digest.clone(),
            project_path: config
                .project_path
                .map(|p| p.to_string_lossy().into_owned()),
            inputs: raw_inputs,
            attached_files,
            pinned_documents,
            accept_recommended: config.accept_recommended,
            vision: config.vision,
            label: initial_label,
            revision,
            working_pinouts: Value::Null,
            project_sha256: None,
            queue: VecDeque::new(),
            shown_items: BTreeMap::new(),
            shown_decisions: BTreeMap::new(),
            pending: None,
            outcome: StepOutcome::Failed {
                run_id,
                error: "run did not start".into(),
            },
            stall_counts: BTreeMap::new(),
        };

        let mut driver = Self {
            bundle: config.bundle,
            run,
            state,
            run_dir: config.run_dir,
            images_dir,
            pages,
            renderer,
            projects,
            turn: None,
            written_rows: 0,
            revision_offset: 0,
            external_change_pending: false,
        };
        driver.attach_session_resources(desk);

        let start_event = view::text(&Value::Object(resolved_inputs)).map(|inputs| Event::Start {
            inputs,
            policies,
            host: HostFacts {
                window: false,
                vision: driver.state.vision,
            },
            via: config.via,
        });
        let narrowed = grant.clone().narrowed(&driver.bundle.loaded.workflow.reach);
        match start_event {
            Ok(event) => {
                if let Err(why) = driver.step_module(&module, event) {
                    driver.fail(why);
                } else {
                    driver.advance_with_module(&module, desk, &narrowed);
                }
            }
            Err(why) => driver.fail(why),
        }
        driver.close_turn(desk, &narrowed);
        driver.snapshot_working_pinouts(desk);
        driver.persist()?;
        Ok(driver)
    }

    /// Record the SHA-256 of the project file just saved to `path` so a later
    /// [`Self::open`] can tell normal CLI reopen apart from an external edit.
    pub fn record_saved_project(&mut self, path: &Path) -> Result<(), String> {
        self.state.project_sha256 = sha256_path(path);
        if let Some(dir) = &self.run_dir {
            write_atomic_json(&dir.join(DRIVER_FILE), &self.state)?;
        }
        Ok(())
    }

    /// Reload a persisted run from `run_dir` against `bundle`, ready for `submit` or `status`.
    pub fn open(
        bundle: Bundle,
        run_dir: &Path,
        limits: PluginLimits,
        desk: &mut dyn Desk,
    ) -> Result<Self, String> {
        let state: DriverState = read_json(&run_dir.join(DRIVER_FILE))?;
        let mut run: Run = read_json(&run_dir.join(RUN_FILE))?;
        run.set_limits(limits);

        let workflow = &bundle.loaded.workflow;
        if state.workflow_id != workflow.id || state.module_sha256 != bundle.module_sha256() {
            return Err(format!(
                "saved run is for {} (module {}), not {} (module {})",
                state.workflow_id,
                state.module_sha256,
                workflow.id,
                bundle.module_sha256()
            ));
        }
        let harness = bundle
            .harnesses
            .iter()
            .find(|h| h.file.name == state.harness)
            .ok_or_else(|| {
                format!(
                    "workflow {} no longer has harness {}",
                    workflow.id, state.harness
                )
            })?;
        if harness.digest != state.harness_digest {
            return Err(format!(
                "saved run used harness {} ({}), but the installed harness digest is {}",
                state.harness, state.harness_digest, harness.digest
            ));
        }

        // Verify pinned input documents BEFORE re-reading PDFs or touching the session.
        if !state.pinned_documents.is_empty() {
            documents::verify_pinned_documents_on_disk(&state.pinned_documents)?;
        }

        // Re-attach PDF documents and KiCad project handles without duplicating blobs.
        let mut inputs = state.inputs.clone();
        add_project_documents(workflow, &mut inputs);
        let capabilities = external_capabilities(state.vision);
        let attached = prepare_files(workflow, &mut inputs, None, &capabilities)?;
        if !state.pinned_documents.is_empty() {
            documents::verify_pinned_documents(
                &state.pinned_documents,
                &attached.documents,
                attached.pages.as_ref(),
            )?;
        }
        let projects = collect_projects(workflow, &mut inputs)?;
        let renderer = attached.pages.as_ref().map(PageStore::renderer);
        let pages = attached.pages;

        let live_engine_rev = desk::with(desk, |session| session.engine().revision());
        let external_change_pending = match (&state.project_path, &state.project_sha256) {
            (Some(path), Some(saved_hash)) => {
                sha256_path(Path::new(path)).as_deref() != Some(saved_hash.as_str())
            }
            _ => false,
        };
        let revision_offset = match (state.revision, live_engine_rev) {
            (Some(saved_rev), Some(engine_rev)) => {
                let target_rev = if external_change_pending {
                    saved_rev.saturating_add(1)
                } else {
                    saved_rev
                };
                (target_rev as i128 - engine_rev as i128).clamp(i64::MIN as i128, i64::MAX as i128)
                    as i64
            }
            _ => 0,
        };

        let driver = Self {
            bundle,
            run,
            state,
            run_dir: Some(run_dir.to_path_buf()),
            images_dir: Some(run_dir.join(IMAGES_DIR)),
            pages,
            renderer,
            projects,
            turn: None,
            written_rows: 0,
            revision_offset,
            external_change_pending,
        };
        driver.attach_session_resources(desk);
        driver.restore_working_pinouts(desk)?;
        Ok(driver)
    }

    /// Current outcome without advancing or mutating the run.
    pub fn outcome(&self) -> &StepOutcome {
        &self.state.outcome
    }

    /// Unique run identifier.
    pub fn run_id(&self) -> &str {
        &self.state.run_id
    }

    /// Workflow identifier.
    pub fn workflow_id(&self) -> &str {
        &self.state.workflow_id
    }

    /// Project file path recorded at start, if any.
    pub fn project_path(&self) -> Option<&str> {
        self.state.project_path.as_deref()
    }

    /// Access the underlying engine [`Run`] state (ledger, blobs, steps, open requests).
    pub fn run(&self) -> &Run {
        &self.run
    }

    /// Validate and deliver `submit` for the current pending yield, then advance
    /// synchronously to the next yield or terminal outcome.
    ///
    /// If `submit` fails schema or contract validation, `Err(message)` is returned
    /// and the run state is left completely unchanged so the caller can fix and resubmit.
    pub fn submit(
        &mut self,
        submit: SubmitAnswer,
        desk: &mut dyn Desk,
        grant: &Grant,
    ) -> Result<&StepOutcome, String> {
        let Some(pending) = self.state.pending.clone() else {
            return Err(match &self.state.outcome {
                StepOutcome::Done { outcome, .. } => {
                    format!("run {} has already ended ({outcome:?})", self.state.run_id)
                }
                StepOutcome::Failed { error, .. } => {
                    format!("run {} has already failed: {error}", self.state.run_id)
                }
                _ => format!("run {} has no pending step to submit to", self.state.run_id),
            });
        };

        // Verify pinned input documents BEFORE mutating any state, running
        // WASM, or touching project revision.
        if !self.state.pinned_documents.is_empty() {
            documents::verify_pinned_documents_on_disk(&self.state.pinned_documents)?;
        }

        // Validate BEFORE mutating any state or running WASM.
        let prepared = match pending {
            PendingYield::Model(model) => self.validate_model_submit(&model, submit)?,
            PendingYield::Decision { request_id } => {
                self.validate_decision_submit(request_id, submit)?
            }
            PendingYield::Item { request_id } => self.validate_item_submit(request_id, submit)?,
        };

        let runtime = WasmiRuntime::new(Limits::DEFAULT);
        let module = runtime
            .load(&self.bundle.module)
            .map_err(|failure| failure.to_string())?;
        self.attach_session_resources(desk);

        // Snapshot pre-step state so a recoverable WASM work-limit/fuel
        // exhaustion leaves the run intact and retryable instead of killing it.
        let saved_run = self.run.clone();
        let saved_state = self.state.clone();

        // Apply the validated answer to run state.
        let event = match prepared {
            ValidatedSubmit::Model {
                request_id,
                answers,
                refusals,
            } => {
                let room = (limits::EVENT_BYTES - EVENT_OVERHEAD) / answers.len().max(1);
                let mut text_answers = Vec::with_capacity(answers.len());
                let mut handles = Vec::with_capacity(answers.len());
                for answer in answers {
                    let written = view::text(&answer)?;
                    text_answers.push(if view::carried(&written)? <= room {
                        written
                    } else {
                        String::new()
                    });
                    handles.push(self.run.blobs.put(answer));
                }
                Event::Model {
                    id: request_id,
                    answers: text_answers,
                    handles,
                    refusals,
                    usage: Usage::default(),
                    samples: Vec::new(),
                }
            }
            ValidatedSubmit::Decision {
                request_id,
                values,
                actor,
            } => {
                self.state.shown_decisions.remove(&request_id);
                Event::Answer {
                    id: request_id,
                    action: "choose".into(),
                    values: view::text(&values)?,
                    actor,
                }
            }
            ValidatedSubmit::Item {
                request_id,
                waits,
                action,
                values,
                actor,
            } => {
                let encoded = view::text(&values)?;
                match waits {
                    Waits::Open => Event::Input {
                        id: request_id,
                        action,
                        values: encoded,
                        actor,
                    },
                    Waits::Once | Waits::No => {
                        self.state.shown_items.remove(&request_id);
                        Event::Answer {
                            id: request_id,
                            action,
                            values: encoded,
                            actor,
                        }
                    }
                }
            }
        };

        self.state.pending = None;
        let narrowed = grant.clone().narrowed(&self.bundle.loaded.workflow.reach);
        if let Err(why) = self.deliver_event(&module, desk, event) {
            self.fail(why);
        } else {
            self.advance_with_module(&module, desk, &narrowed);
        }
        if let StepOutcome::Failed { error, .. } = &self.state.outcome
            && is_recoverable_limit_error(error)
        {
            let err = error.clone();
            self.run = saved_run;
            self.state = saved_state;
            self.close_turn(desk, &narrowed);
            return Err(format!(
                "{err} (run state preserved; retry this step with a smaller answer or batch)"
            ));
        }
        self.close_turn(desk, &narrowed);
        self.snapshot_working_pinouts(desk);
        self.persist()?;
        Ok(&self.state.outcome)
    }

    fn harness(&self) -> Result<&Harness, String> {
        self.bundle
            .harnesses
            .iter()
            .find(|h| h.file.name == self.state.harness)
            .ok_or_else(|| {
                format!(
                    "workflow {} has no harness {}",
                    self.state.workflow_id, self.state.harness
                )
            })
    }

    fn attach_session_resources(&self, desk: &mut dyn Desk) {
        let pages = self.pages.clone();
        let projects = self.projects.clone();
        let _ = desk::with(desk, move |session| {
            session.ensure_generators();
            if let Some(pages) = pages {
                let store: Box<dyn Documents> = Box::new(pages);
                session.attach_documents(Some(store));
            }
            if !projects.is_empty() {
                let sources: Box<dyn sparksmith_automation::session::kicad::KicadSources> =
                    Box::new(Projects(projects));
                session.attach_kicad(Some(sources));
            }
        });
    }

    fn validate_model_submit(
        &self,
        model: &PendingModel,
        submit: SubmitAnswer,
    ) -> Result<ValidatedSubmit, String> {
        if let Some(refusal) = submit.refusal {
            if refusal.code.trim().is_empty() || refusal.message.trim().is_empty() {
                return Err("refusal requires non-empty code and message".into());
            }
            return Ok(ValidatedSubmit::Model {
                request_id: model.request_id,
                answers: Vec::new(),
                refusals: vec![refusal],
            });
        }

        let candidates: Vec<Value> = match (submit.answer, submit.answers) {
            (Some(_), Some(_)) => {
                return Err("provide either `answer` or `answers`, not both".into());
            }
            (None, None) => {
                return Err(format!(
                    "step '{}' (schema '{}') expects `answer` (or `answers` / `refusal`)",
                    model.prompt_name, model.schema_name
                ));
            }
            (Some(single), None) => {
                if model.samples <= 1 {
                    vec![single]
                } else if submit.broadcast {
                    vec![single; model.samples as usize]
                } else {
                    return Err(format!(
                        "step '{}' requested {} samples; pass `answers` with {} items or set `broadcast: true`",
                        model.prompt_name, model.samples, model.samples
                    ));
                }
            }
            (None, Some(list)) => {
                if list.is_empty() {
                    return Err("`answers` must contain at least one answer object".into());
                }
                if list.len() > model.samples.max(1) as usize {
                    return Err(format!(
                        "step '{}' requested at most {} sample(s), received {}",
                        model.prompt_name,
                        model.samples.max(1),
                        list.len()
                    ));
                }
                list
            }
        };

        let harness = self.harness()?;
        let schema_path = format!("schemas/{}.json", model.schema_name);
        let schema_text = harness.text(&schema_path)?;
        let output: Output = serde_json::from_str(schema_text)
            .map_err(|e| format!("harness {}: {schema_path}: {e}", harness.file.name))?;

        let mut errors = Vec::new();
        for (idx, candidate) in candidates.iter().enumerate() {
            if let Err(problems) = output.check_value(candidate) {
                for problem in problems {
                    let prefix = if candidates.len() > 1 {
                        format!("answers[{idx}]")
                    } else {
                        String::new()
                    };
                    errors.push(format!("{prefix}{problem}"));
                }
            }
        }
        if !errors.is_empty() {
            let mut message = format!(
                "answer failed schema '{}' validation: {}",
                model.schema_name,
                errors.join("; ")
            );
            if let Some(example) = &output.example {
                message.push_str(&format!(" (example: {example})"));
            }
            return Err(message);
        }

        Ok(ValidatedSubmit::Model {
            request_id: model.request_id,
            answers: candidates,
            refusals: Vec::new(),
        })
    }

    fn validate_decision_submit(
        &self,
        request_id: u32,
        submit: SubmitAnswer,
    ) -> Result<ValidatedSubmit, String> {
        let actor = normalize_external_actor(submit.actor.as_deref())?;
        let Some(shown) = self.state.shown_decisions.get(&request_id) else {
            return Err(format!("decision request {request_id} is no longer open"));
        };
        if let Some(action) = submit.action.as_deref()
            && action != "choose"
        {
            return Err(format!(
                "decision '{}' expects action \"choose\", not {action:?}",
                shown.decision.id
            ));
        }
        let (chosen, payload) = if submit.accept_recommended {
            if shown.recommended.is_empty() {
                return Err(format!(
                    "decision '{}' has no recommended value; supply `value` explicitly",
                    shown.decision.id
                ));
            }
            let rec = shown.recommended.clone();
            (rec.clone(), json!({"value": rec}))
        } else {
            let structured = submit.values.or_else(|| {
                submit
                    .answer
                    .filter(|v| v.is_object())
            });
            match (submit.value, structured) {
                (value_opt, Some(Value::Object(mut map))) => {
                    let chosen = match value_opt {
                        Some(v) => v,
                        None => map
                            .get("value")
                            .and_then(Value::as_str)
                            .map(str::to_owned)
                            .ok_or_else(|| {
                                format!(
                                    "decision '{}' expects `value` or `values: {{\"value\": \"...\"}}`",
                                    shown.decision.id
                                )
                            })?,
                    };
                    map.insert("value".into(), Value::String(chosen.clone()));
                    (chosen, Value::Object(map))
                }
                (Some(value), None) => (value.clone(), json!({"value": value})),
                (_, Some(_)) => {
                    return Err(format!(
                        "decision '{}' expects `values` to be a JSON object",
                        shown.decision.id
                    ));
                }
                (None, None) => {
                    return Err(format!(
                        "decision '{}' expects `value`, `values: {{\"value\": \"...\"}}`, or `accept_recommended: true`",
                        shown.decision.id
                    ));
                }
            }
        };

        if !shown.decision.candidates.is_empty()
            && !matches!(
                shown.decision.id.as_str(),
                "part/number" | "pages/revise" | "marking/page"
            )
            && !shown
                .decision
                .candidates
                .iter()
                .any(|candidate| candidate.value == chosen)
        {
            let allowed: Vec<&str> = shown
                .decision
                .candidates
                .iter()
                .map(|c| c.value.as_str())
                .collect();
            return Err(format!(
                "decision '{}' has no candidate {:?}; choose one of: {}",
                shown.decision.id,
                chosen,
                allowed.join(", ")
            ));
        }

        Ok(ValidatedSubmit::Decision {
            request_id,
            values: payload,
            actor,
        })
    }

    fn validate_item_submit(
        &self,
        request_id: u32,
        submit: SubmitAnswer,
    ) -> Result<ValidatedSubmit, String> {
        let actor = normalize_external_actor(submit.actor.as_deref())?;
        let Some(shown) = self.state.shown_items.get(&request_id) else {
            return Err(format!("item request {request_id} is no longer open"));
        };
        let layout = load_item_layout(&self.bundle, &shown.layout);
        let (action, values) = if submit.accept_recommended {
            let recommended = layout_primary_action(&self.bundle, &shown.layout).ok_or_else(|| {
                format!(
                    "item layout '{}' has no primary/recommended action; supply `action` explicitly",
                    shown.layout
                )
            })?;
            (recommended, json!({}))
        } else {
            let action = submit.action.ok_or_else(|| {
                format!(
                    "item layout '{}' expects `action` (or `accept_recommended: true`)",
                    shown.layout
                )
            })?;
            if action.trim().is_empty() {
                return Err(format!(
                    "item layout '{}' requires a non-empty `action`",
                    shown.layout
                ));
            }
            if let Some(parsed) = &layout
                && !parsed.actions.is_empty()
                && !parsed.actions.iter().any(|a| a.id == action)
            {
                let allowed: Vec<&str> = parsed.actions.iter().map(|a| a.id.as_str()).collect();
                return Err(format!(
                    "item layout '{}' has no action {:?}; choose one of: {}",
                    shown.layout,
                    action,
                    allowed.join(", ")
                ));
            }
            let values = submit.values.unwrap_or_else(|| json!({}));
            if !values.is_object() {
                return Err("item `values` must be a JSON object matching ItemAnswer".into());
            }
            serde_json::from_value::<ItemAnswer>(values.clone())
                .map_err(|e| format!("invalid ItemAnswer `values` for '{}': {e}", shown.layout))?;
            (action, values)
        };

        Ok(ValidatedSubmit::Item {
            request_id,
            waits: shown.waits,
            action,
            values,
            actor,
        })
    }

    fn step_module(
        &mut self,
        module: &sparksmith_generators::Loaded<'_>,
        event: Event,
    ) -> Result<(), String> {
        let requests = self.run.deliver(module, event)?;
        self.state.queue.extend(requests);
        Ok(())
    }

    fn logical_revision(&self, engine_rev: u64) -> u64 {
        engine_rev.saturating_add_signed(self.revision_offset)
    }

    fn snapshot_working_pinouts(&mut self, desk: &mut dyn Desk) {
        if let Some(pinouts) = desk::with(desk, |session| session.export_working_pinouts()) {
            self.state.working_pinouts = pinouts;
        }
    }

    fn restore_working_pinouts(&self, desk: &mut dyn Desk) -> Result<(), String> {
        if self.state.working_pinouts.is_null() {
            return Ok(());
        }
        let pinouts = self.state.working_pinouts.clone();
        match desk::with(desk, move |session| session.import_working_pinouts(pinouts)) {
            Some(Ok(())) => Ok(()),
            Some(Err(why)) => Err(why.to_string()),
            None => Ok(()),
        }
    }

    fn deliver_event(
        &mut self,
        module: &sparksmith_generators::Loaded<'_>,
        desk: &mut dyn Desk,
        event: Event,
    ) -> Result<(), String> {
        if !matches!(event, Event::Start { .. } | Event::Cancel)
            && let (Some(known), Some(engine_now)) = (
                self.state.revision,
                desk::with(desk, |session| session.engine().revision()),
            )
        {
            let now = self.logical_revision(engine_now);
            let externally_changed = std::mem::take(&mut self.external_change_pending);
            if known != now || externally_changed {
                self.state.revision = Some(now);
                let (touched, more) = if externally_changed || self.revision_offset != 0 {
                    (Vec::new(), true)
                } else {
                    match desk::with(desk, move |session| session.touched_since(known)).flatten() {
                        Some(mut touched) => {
                            let more = touched.len() > limits::LIST;
                            touched.truncate(limits::LIST);
                            touched.retain(|name| name.len() <= limits::NAME_BYTES);
                            (touched, more)
                        }
                        None => (Vec::new(), true),
                    }
                };
                self.step_module(
                    module,
                    Event::Changed {
                        revision: now,
                        touched,
                        more,
                    },
                )?;
            }
        }
        self.step_module(module, event)
    }

    fn open_turn(&mut self, desk: &mut dyn Desk, grant: &Grant) -> Result<(), Refusal> {
        if self.turn.is_some() {
            return Ok(());
        }
        let reply = desk.call(
            grant,
            None,
            "project.turn_begin",
            json!({"label": self.state.label}),
        );
        let result = envelope(reply)?;
        let turn = result["turn"].as_str().ok_or_else(|| {
            refused(
                "host.turn",
                format!("project.turn_begin answered no turn: {result}"),
            )
        })?;
        self.turn = Some(turn.to_owned());
        Ok(())
    }

    fn close_turn(&mut self, desk: &mut dyn Desk, grant: &Grant) {
        let Some(turn) = self.turn.take() else {
            return;
        };
        let _ = desk.call(grant, None, "project.turn_end", json!({"turn": turn}));
    }

    fn reply_event(
        &mut self,
        id: u32,
        want: &[String],
        result: Result<Value, Refusal>,
        revision: Option<u64>,
    ) -> Result<Event, String> {
        if revision.is_some() {
            self.state.revision = revision;
        }
        Ok(match result {
            Ok(value) => {
                let (seen, cut) = view::view(&value, want, limits::EVENT_BYTES - EVENT_OVERHEAD)?;
                Event::Reply {
                    id,
                    handle: self.run.blobs.put(value),
                    view: seen,
                    cut,
                    revision,
                    refusal: None,
                }
            }
            Err(refusal) => Event::Reply {
                id,
                handle: String::new(),
                view: String::new(),
                cut: false,
                revision,
                refusal: Some(refusal),
            },
        })
    }

    fn advance_with_module(
        &mut self,
        module: &sparksmith_generators::Loaded<'_>,
        desk: &mut dyn Desk,
        grant: &Grant,
    ) {
        loop {
            if let Some(ended) = self.run.ended().cloned() {
                while let Some(request) = self.state.queue.pop_front() {
                    if request.id().is_none()
                        && let Err(why) = self.carry_out_fire_and_forget(request, desk, grant)
                    {
                        self.fail(why);
                        return;
                    }
                }
                let result = serde_json::from_str::<Value>(&ended.result)
                    .unwrap_or(Value::String(ended.result));
                self.state.pending = None;
                self.state.outcome = StepOutcome::Done {
                    run_id: self.state.run_id.clone(),
                    workflow_id: self.state.workflow_id.clone(),
                    outcome: ended.outcome,
                    summary: ended.summary,
                    result,
                    steps: self.run.steps(),
                    ledger_counts: LedgerCounts::of(&self.run.ledger),
                };
                return;
            }

            if let Some(request) = self.state.queue.pop_front() {
                match request {
                    Request::Call {
                        id,
                        entry,
                        params,
                        want,
                        dry_run,
                    } => {
                        let ledger = if params.contains(LEDGER) {
                            self.run.ledger.value()
                        } else {
                            Value::Null
                        };
                        let call_result = match view::parse(&params, limits::TEXT_BYTES)
                            .and_then(|parsed| self.run.blobs.resolve(&parsed, &ledger))
                        {
                            Ok(mut resolved) => self.open_turn(desk, grant).and_then(|()| {
                                if entry == documents::DOCUMENT_PAGE
                                    && let Some(renderer) = &self.renderer
                                {
                                    renderer.prepare(&resolved);
                                }
                                // Translate a plugin's logical `expected_revision` back to the
                                // live reopened `Engine::revision()` so `desk.call` does not
                                // collide with a duplicate/mismatched `expected_revision`.
                                if let (Some(map), Some(engine_rev)) = (
                                    resolved.as_object_mut(),
                                    desk::with(desk, |session| session.engine().revision()),
                                ) && let Some(req_rev) =
                                    map.get("expected_revision").and_then(Value::as_u64)
                                {
                                    let logical_now = self.logical_revision(engine_rev);
                                    if req_rev == logical_now {
                                        map.remove("expected_revision");
                                    }
                                }
                                let raw = if dry_run {
                                    desk.rehearse(grant, self.turn.as_deref(), &entry, resolved)
                                } else {
                                    desk.call(grant, self.turn.as_deref(), &entry, resolved)
                                };
                                envelope(raw)
                            }),
                            Err(why) => Err(refused("malformed_request", why)),
                        };
                        let revision = desk::with(desk, |session| session.engine().revision())
                            .map(|r| self.logical_revision(r));
                        let event = match self.reply_event(id, &want, call_result, revision) {
                            Ok(event) => event,
                            Err(why) => {
                                self.fail(why);
                                return;
                            }
                        };
                        if let Err(why) = self.deliver_event(module, desk, event) {
                            self.fail(why);
                            return;
                        }
                        continue;
                    }
                    Request::Data { id, file, want } => {
                        let result = if file == LEDGER {
                            Ok(self.run.ledger.value())
                        } else if let Some(held) = self.run.blobs.get(&file) {
                            Ok(held.clone())
                        } else {
                            self.read_bundle_data(&file)
                        };
                        let event = match result {
                            Ok(value) => match view::view(
                                &value,
                                &want,
                                limits::EVENT_BYTES - EVENT_OVERHEAD,
                            ) {
                                Ok((seen, cut)) => Event::Reply {
                                    id,
                                    handle: file,
                                    view: seen,
                                    cut,
                                    revision: None,
                                    refusal: None,
                                },
                                Err(why) => {
                                    self.fail(why);
                                    return;
                                }
                            },
                            Err(refusal) => Event::Reply {
                                id,
                                handle: String::new(),
                                view: String::new(),
                                cut: false,
                                revision: None,
                                refusal: Some(refusal),
                            },
                        };
                        if let Err(why) = self.deliver_event(module, desk, event) {
                            self.fail(why);
                            return;
                        }
                        continue;
                    }
                    Request::Model {
                        id,
                        prompt,
                        values,
                        context,
                        schema,
                        tools,
                        samples,
                    } => {
                        match self.prepare_model_yield(
                            id, &prompt, &values, &context, &schema, &tools, samples,
                        ) {
                            Ok(outcome) => {
                                self.state.pending = Some(PendingYield::Model(PendingModel {
                                    request_id: id,
                                    prompt_name: prompt,
                                    schema_name: schema,
                                    samples,
                                }));
                                self.state.outcome = outcome;
                                return;
                            }
                            Err(refusal) => {
                                let event = Event::Model {
                                    id,
                                    answers: Vec::new(),
                                    handles: Vec::new(),
                                    refusals: vec![refusal],
                                    usage: Usage::default(),
                                    samples: Vec::new(),
                                };
                                if let Err(why) = self.deliver_event(module, desk, event) {
                                    self.fail(why);
                                    return;
                                }
                                continue;
                            }
                        }
                    }
                    Request::Item {
                        id,
                        layout,
                        data,
                        waits,
                        place,
                    } => {
                        let resolved = match view::parse(&data, limits::TEXT_BYTES)
                            .and_then(|parsed| self.run.blobs.resolve(&parsed, &Value::Null))
                        {
                            Ok(resolved) => resolved,
                            Err(why) => {
                                self.fail(why);
                                return;
                            }
                        };
                        if waits != Waits::No {
                            self.state.shown_items.insert(
                                id,
                                ShownItemSnapshot {
                                    id,
                                    layout,
                                    data: resolved,
                                    waits,
                                    place,
                                },
                            );
                        }
                        continue;
                    }
                    Request::Decide {
                        id,
                        decision,
                        recommended,
                    } => {
                        self.state.shown_decisions.insert(
                            id,
                            ShownDecisionSnapshot {
                                id,
                                decision,
                                recommended,
                            },
                        );
                        continue;
                    }
                    Request::Sub { id, plugin, .. } => {
                        let result = json!({
                            "error": format!(
                                "External workflow driver does not run child workflow {plugin} yet."
                            )
                        });
                        let encoded = match view::text(&result) {
                            Ok(text) => text,
                            Err(why) => {
                                self.fail(why);
                                return;
                            }
                        };
                        let event = Event::Child {
                            id,
                            outcome: Outcome::Failed,
                            result: encoded,
                            ledger: String::new(),
                        };
                        if let Err(why) = self.deliver_event(module, desk, event) {
                            self.fail(why);
                            return;
                        }
                        continue;
                    }
                    other => {
                        if let Err(why) = self.carry_out_fire_and_forget(other, desk, grant) {
                            self.fail(why);
                            return;
                        }
                        continue;
                    }
                }
            }

            // Queue is empty: inspect open waiting requests (Decide / Item / Listen).
            let open: Vec<(u32, Open)> = self
                .run
                .open()
                .iter()
                .filter(|(_, kind)| matches!(kind, Open::Decide | Open::Item(_) | Open::Listen))
                .map(|(id, kind)| (*id, *kind))
                .collect();
            if open.is_empty() {
                self.fail(
                    "The run has requests open that nothing answers. The run was stopped.".into(),
                );
                return;
            }

            // Try to yield (or auto-answer under accept_recommended) the first open request.
            let mut auto_event: Option<Event> = None;
            let mut yielded: Option<(PendingYield, StepOutcome)> = None;

            for (id, kind) in open {
                match kind {
                    Open::Decide => {
                        let Some(shown) = self.state.shown_decisions.get(&id).cloned() else {
                            continue;
                        };
                        let rec = safe_recommended_decision(&shown.decision, &shown.recommended);
                        if self.state.accept_recommended
                            && let Some(choice) = rec
                            && !self.is_stalled(&format!(
                                "decision:{}:{}",
                                shown.decision.id,
                                serde_json::to_string(&shown.decision).unwrap_or_default()
                            ))
                        {
                            self.state.shown_decisions.remove(&id);
                            match view::text(&json!({"value": choice})) {
                                Ok(values) => {
                                    auto_event = Some(Event::Answer {
                                        id,
                                        action: "choose".into(),
                                        values,
                                        actor: "agent".into(),
                                    });
                                    break;
                                }
                                Err(why) => {
                                    self.fail(why);
                                    return;
                                }
                            }
                        }
                        let example_value = shown
                            .decision
                            .candidates
                            .first()
                            .map(|c| c.value.clone())
                            .filter(|v| !v.is_empty())
                            .or_else(|| {
                                (!shown.recommended.is_empty()).then(|| shown.recommended.clone())
                            })
                            .unwrap_or_else(|| "<candidate value>".to_owned());
                        yielded = Some((
                            PendingYield::Decision { request_id: id },
                            StepOutcome::NeedsDecision {
                                run_id: self.state.run_id.clone(),
                                request_id: id,
                                workflow_id: self.state.workflow_id.clone(),
                                step: self.run.steps(),
                                decision: shown.decision,
                                recommended: shown.recommended,
                                expected_submit: json!({
                                    "action": "choose",
                                    "values": { "value": example_value }
                                }),
                            },
                        ));
                        break;
                    }
                    Open::Item(waits) => {
                        let Some(shown) = self.state.shown_items.get(&id).cloned() else {
                            continue;
                        };
                        let recommended_action = layout_primary_action(&self.bundle, &shown.layout);
                        if self.state.accept_recommended
                            && let Some(action) = recommended_action.clone()
                            && !self
                                .is_stalled(&format!("item:{}\u{0}{}", shown.layout, shown.data))
                        {
                            let event = match waits {
                                Waits::Open => Event::Input {
                                    id,
                                    action,
                                    values: "{}".into(),
                                    actor: "agent".into(),
                                },
                                Waits::Once | Waits::No => {
                                    self.state.shown_items.remove(&id);
                                    Event::Answer {
                                        id,
                                        action,
                                        values: "{}".into(),
                                        actor: "agent".into(),
                                    }
                                }
                            };
                            auto_event = Some(event);
                            break;
                        }
                        let outcome = self.build_item_yield(shown, recommended_action);
                        yielded = Some((PendingYield::Item { request_id: id }, outcome));
                        break;
                    }
                    Open::Listen => continue,
                    _ => continue,
                }
            }

            if let Some(event) = auto_event {
                if let Err(why) = self.deliver_event(module, desk, event) {
                    self.fail(why);
                    return;
                }
                continue;
            }
            if let Some((pending, outcome)) = yielded {
                self.state.pending = Some(pending);
                self.state.outcome = outcome;
                return;
            }
            self.fail(
                "The run waits on an unsupported open request (listen with no signal source)."
                    .into(),
            );
            return;
        }
    }

    fn carry_out_fire_and_forget(
        &mut self,
        request: Request,
        desk: &mut dyn Desk,
        grant: &Grant,
    ) -> Result<(), String> {
        match request {
            Request::Close { id } => {
                self.state.shown_items.remove(&id);
                self.state.shown_decisions.remove(&id);
                Ok(())
            }
            Request::Checkpoint { label } => {
                self.close_turn(desk, grant);
                self.state.label = label;
                Ok(())
            }
            Request::Item {
                id,
                layout,
                data,
                waits,
                place,
            } => {
                if waits != Waits::No {
                    let parsed = view::parse(&data, limits::TEXT_BYTES)?;
                    let resolved = self.run.blobs.resolve(&parsed, &Value::Null)?;
                    self.state.shown_items.insert(
                        id,
                        ShownItemSnapshot {
                            id,
                            layout,
                            data: resolved,
                            waits,
                            place,
                        },
                    );
                }
                Ok(())
            }
            Request::Listen { .. } | Request::Record { .. } | Request::Done { .. } => Ok(()),
            _ => Ok(()),
        }
    }

    fn read_bundle_data(&self, file: &str) -> Result<Value, Refusal> {
        let harness = self
            .harness()
            .map_err(|why| refused("plugin.harness", why))?;
        let bytes = self
            .bundle
            .file(harness, file)
            .ok_or_else(|| refused("plugin.no_file", format!("The plugin has no file {file}.")))?;
        let text = std::str::from_utf8(bytes)
            .map_err(|_| refused("plugin.file", format!("{file} is not text.")))?;
        Ok(serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_owned())))
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_model_yield(
        &self,
        request_id: u32,
        prompt_name: &str,
        values_text: &str,
        context_handles: &[String],
        schema_name: &str,
        tools: &[String],
        samples: u32,
    ) -> Result<StepOutcome, Refusal> {
        let harness = self
            .harness()
            .map_err(|why| refused("harness.missing", why))?;
        let harness_name = &harness.file.name;
        let prompt_template = harness
            .text(&format!("prompts/{prompt_name}.md"))
            .map_err(|why| refused("harness.prompt", why))?;
        let schema_text = harness
            .text(&format!("schemas/{schema_name}.json"))
            .map_err(|why| refused("harness.schema", why))?;
        let schema_value: Value = serde_json::from_str(schema_text)
            .map_err(|e| refused("harness.schema", format!("schemas/{schema_name}.json: {e}")))?;
        let output: Output = serde_json::from_value(schema_value.clone())
            .map_err(|e| refused("harness.schema", format!("schemas/{schema_name}.json: {e}")))?;
        if let Some(tool) = tools.iter().find(|t| !harness.file.tools.contains(t)) {
            return Err(refused(
                "harness.tools",
                format!(
                    "The harness {harness_name} does not list {tool} among the entries a model request may use."
                ),
            ));
        }

        let values = view::parse(values_text, limits::TEXT_BYTES)
            .map_err(|why| refused("malformed_request", why))?;
        let mut context = Vec::with_capacity(context_handles.len());
        let mut image_paths = Vec::new();
        let mut attached_pages: BTreeSet<(String, u32)> = BTreeSet::new();
        let mut extracted_from_blob = Vec::with_capacity(context_handles.len());
        for (idx, handle) in context_handles.iter().enumerate() {
            let held = self.run.blobs.get(handle).ok_or_else(|| {
                refused(
                    "malformed_request",
                    format!("The handle {handle} is not one this run holds."),
                )
            })?;
            let mut view_blob = held.clone();
            let extracted = if let Some(dir) = &self.images_dir {
                extract_png_from_blob(
                    dir,
                    request_id,
                    idx,
                    &mut view_blob,
                    &mut image_paths,
                    &mut attached_pages,
                )
            } else {
                false
            };
            extracted_from_blob.push(extracted);
            context.push(view_blob);
        }
        if let (Some(dir), Some(pages)) = (&self.images_dir, &self.pages) {
            for (idx, (view_blob, already_extracted)) in
                context.iter_mut().zip(extracted_from_blob).enumerate()
            {
                if already_extracted {
                    continue;
                }
                attach_sparse_page_images(
                    pages,
                    dir,
                    request_id,
                    idx,
                    view_blob,
                    &mut image_paths,
                    &mut attached_pages,
                );
            }
        }

        let rendered_prompt = fill(prompt_template, &values, prompt_name, &output);
        Ok(StepOutcome::NeedsModel {
            run_id: self.state.run_id.clone(),
            request_id,
            workflow_id: self.state.workflow_id.clone(),
            step: self.run.steps(),
            prompt_name: prompt_name.to_owned(),
            schema_name: schema_name.to_owned(),
            prompt: rendered_prompt,
            schema: schema_value,
            context,
            image_paths,
            tools: tools.to_vec(),
            samples,
            values,
        })
    }

    fn build_item_yield(
        &self,
        shown: ShownItemSnapshot,
        recommended_action: Option<String>,
    ) -> StepOutcome {
        let parsed = load_item_layout(&self.bundle, &shown.layout);
        let title = parsed
            .as_ref()
            .and_then(|layout| resolve_layout_title(layout, &shown.data))
            .or_else(|| {
                shown
                    .data
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let summary = parsed
            .as_ref()
            .and_then(|layout| resolve_layout_summary(layout, &shown.data))
            .or_else(|| {
                shown
                    .data
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let layout_spec = match &parsed {
            Some(layout) => describe_item_layout(layout, title.as_deref()),
            None => json!({ "name": shown.layout }),
        };
        let action_hint = match &parsed {
            Some(layout) if !layout.actions.is_empty() => {
                let ids: Vec<&str> = layout.actions.iter().map(|a| a.id.as_str()).collect();
                recommended_action
                    .clone()
                    .unwrap_or_else(|| ids.first().copied().unwrap_or("apply").to_owned())
            }
            _ => recommended_action
                .clone()
                .unwrap_or_else(|| "<action_key>".to_owned()),
        };
        let expected_submit = json!({
            "action": action_hint,
            "values": {
                "fields": {},
                "cells": [],
                "chosen": {}
            }
        });
        StepOutcome::NeedsItem {
            run_id: self.state.run_id.clone(),
            request_id: shown.id,
            workflow_id: self.state.workflow_id.clone(),
            step: self.run.steps(),
            layout: shown.layout,
            waits: shown.waits,
            place: shown.place,
            title,
            summary,
            data: shown.data,
            layout_spec,
            recommended_action,
            expected_submit,
        }
    }

    fn is_stalled(&mut self, key: &str) -> bool {
        let count = self.state.stall_counts.entry(key.to_owned()).or_insert(0);
        *count += 1;
        *count > STALL_AFTER
    }

    fn fail(&mut self, error: String) {
        self.state.pending = None;
        self.state.outcome = StepOutcome::Failed {
            run_id: self.state.run_id.clone(),
            error,
        };
    }

    fn persist(&mut self) -> Result<(), String> {
        let Some(dir) = &self.run_dir else {
            return Ok(());
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;

        // Append any new step rows to record.jsonl.
        let new_rows = self.run.rows().get(self.written_rows..).unwrap_or_default();
        if !new_rows.is_empty() {
            let record_path = dir.join(RECORD_FILE);
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&record_path)
                .map_err(|e| format!("{}: {e}", record_path.display()))?;
            for row in new_rows {
                serde_json::to_writer(&mut file, row)
                    .map_err(|e| format!("{}: {e}", record_path.display()))?;
                file.write_all(b"\n")
                    .map_err(|e| format!("{}: {e}", record_path.display()))?;
            }
            self.written_rows = self.run.rows().len();
        }

        write_atomic_json(&dir.join(RUN_FILE), &self.run)?;
        write_atomic_json(&dir.join(DRIVER_FILE), &self.state)?;
        Ok(())
    }
}

enum ValidatedSubmit {
    Model {
        request_id: u32,
        answers: Vec<Value>,
        refusals: Vec<Refusal>,
    },
    Decision {
        request_id: u32,
        values: Value,
        actor: String,
    },
    Item {
        request_id: u32,
        waits: Waits,
        action: String,
        values: Value,
        actor: String,
    },
}

fn is_recoverable_limit_error(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("work limit") || lower.contains("out of fuel") || lower.contains("fuel limit")
}

fn normalize_external_actor(raw: Option<&str>) -> Result<String, String> {
    match raw.map(str::trim) {
        None | Some("") | Some("agent") => Ok("agent".into()),
        Some("person") => Ok("person".into()),
        Some(other) => Err(format!(
            "invalid `actor` {other:?}; expected \"agent\" or \"person\""
        )),
    }
}

fn safe_recommended_decision(decision: &Decision, recommended: &str) -> Option<String> {
    if recommended.is_empty() {
        return None;
    }
    if decision.candidates.is_empty() || decision.candidates.iter().any(|c| c.value == recommended)
    {
        return Some(recommended.to_owned());
    }
    None
}

fn load_item_layout(bundle: &Bundle, layout: &str) -> Option<ItemLayout> {
    let bytes = bundle.data.get(&format!("{ITEM_LAYOUTS}{layout}.json"))?;
    serde_json::from_slice(bytes).ok()
}

fn resolve_layout_title(layout: &ItemLayout, data: &Value) -> Option<String> {
    if let Some(pointer) = &layout.title_at
        && let Some(text) = data.pointer(pointer).and_then(Value::as_str)
        && !text.is_empty()
    {
        return Some(text.to_owned());
    }
    if !layout.title.is_empty() {
        return Some(layout.title.clone());
    }
    None
}

fn resolve_layout_summary(layout: &ItemLayout, data: &Value) -> Option<String> {
    if let Some(text) = data.get("summary").and_then(Value::as_str)
        && !text.is_empty()
    {
        return Some(text.to_owned());
    }
    for part in &layout.parts {
        if let Part::Text { at, .. } = part
            && let Some(text) = data.pointer(at).and_then(Value::as_str)
            && !text.is_empty()
        {
            return Some(text.to_owned());
        }
    }
    None
}

fn describe_item_layout(layout: &ItemLayout, resolved_title: Option<&str>) -> Value {
    let mut forms = Vec::new();
    let mut tables = Vec::new();
    let mut options = Vec::new();
    let mut tabs = Vec::new();
    collect_layout_controls(
        &layout.parts,
        &mut forms,
        &mut tables,
        &mut options,
        &mut tabs,
    );
    let actions: Vec<Value> = layout
        .actions
        .iter()
        .map(|a: &Action| {
            json!({
                "id": a.id,
                "title": a.title,
                "primary": a.primary,
            })
        })
        .collect();
    json!({
        "name": layout.name,
        "title": resolved_title.unwrap_or(&layout.title),
        "actions": actions,
        "forms": forms,
        "tables": tables,
        "options": options,
        "tabs": tabs,
        "parts": layout.parts,
    })
}

fn describe_column(column: &Column) -> Value {
    json!({
        "id": column.id,
        "title": column.title,
        "kind": column.kind,
        "editable": column.editable,
        "options": column.options,
    })
}

fn collect_layout_controls(
    parts: &[Part],
    forms: &mut Vec<Value>,
    tables: &mut Vec<Value>,
    options: &mut Vec<Value>,
    tabs: &mut Vec<Value>,
) {
    for part in parts {
        match part {
            Part::Stack { parts } | Part::Row { parts } | Part::Grid { parts, .. } => {
                collect_layout_controls(parts, forms, tables, options, tabs);
            }
            Part::Section { parts, .. } | Part::Each { parts, .. } => {
                collect_layout_controls(parts, forms, tables, options, tabs);
            }
            Part::Tabs { id, tabs: items } => {
                tabs.push(json!({
                    "id": id,
                    "tabs": items.iter().map(|t| json!({"id": t.id, "title": t.title})).collect::<Vec<_>>(),
                }));
                for tab in items {
                    collect_layout_controls(&tab.parts, forms, tables, options, tabs);
                }
            }
            Part::Fields { at, fields } => {
                forms.push(json!({
                    "at": at,
                    "fields": fields.iter().map(describe_column).collect::<Vec<_>>(),
                }));
            }
            Part::Table {
                id,
                at,
                key,
                columns,
                select,
                tree,
            } => {
                let editable_columns: Vec<&str> = columns
                    .iter()
                    .filter(|c| c.editable)
                    .map(|c| c.id.as_str())
                    .collect();
                tables.push(json!({
                    "id": id,
                    "at": at,
                    "key": key,
                    "select": select,
                    "tree": tree,
                    "editable_columns": editable_columns,
                    "columns": columns.iter().map(describe_column).collect::<Vec<_>>(),
                }));
            }
            Part::Options { id, at } => {
                options.push(json!({ "id": id, "at": at }));
            }
            _ => {}
        }
    }
}

/// Maximum sparse/diagram-only PDF pages automatically rendered into
/// `image_paths` for a single `document_text` context blob.
const MAX_AUTO_SPARSE_IMAGES: usize = 8;

/// Extract base64-encoded PNG data from a context blob (either a rendered
/// `assist.document_page` reply or a held PNG blob), write it as a real `.png`
/// file in `images_dir`, append its path to `image_paths`, and replace the raw
/// base64 field in `blob` with a compact reference to the written file.
/// Returns `true` when an image was extracted from `blob`.
fn extract_png_from_blob(
    images_dir: &Path,
    request_id: u32,
    ctx_idx: usize,
    blob: &mut Value,
    image_paths: &mut Vec<String>,
    attached_pages: &mut BTreeSet<(String, u32)>,
) -> bool {
    let document = blob
        .get("document")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let page = blob.get("page").and_then(Value::as_u64);
    let target = if blob
        .get("image")
        .and_then(|img| img.get("media_type"))
        .and_then(Value::as_str)
        == Some("image/png")
    {
        blob.get_mut("image")
    } else if blob.get("media_type").and_then(Value::as_str) == Some("image/png") {
        Some(blob)
    } else {
        None
    };

    let Some(img_obj) = target else {
        return false;
    };
    let Some(b64) = img_obj.get("data").and_then(Value::as_str) else {
        return false;
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) else {
        return false;
    };
    if std::fs::create_dir_all(images_dir).is_err() {
        return false;
    }
    let filename = match page {
        Some(p) => format!("req-{request_id}-ctx-{ctx_idx}-page-{p}.png"),
        None => format!("req-{request_id}-ctx-{ctx_idx}.png"),
    };
    let path = images_dir.join(filename);
    if std::fs::write(&path, &bytes).is_err() {
        return false;
    }
    let path_str = path.to_string_lossy().into_owned();
    if let Some(map) = img_obj.as_object_mut() {
        map.insert(
            "data".into(),
            Value::String(format!(
                "<png extracted to {path_str} ({} bytes)>",
                bytes.len()
            )),
        );
        map.insert("image_path".into(), Value::String(path_str.clone()));
    }
    if let (Some(doc), Some(p)) = (document, page.and_then(|p| u32::try_from(p).ok())) {
        attached_pages.insert((doc, p));
    }
    image_paths.push(path_str);
    true
}

/// When a `document_text` context blob contains sparse/diagram-only pages
/// (fewer than [`documents::SPARSE_PAGE_CHARS`] characters of extracted text),
/// render each such page to a `.png` file in `images_dir` and append its path
/// to `image_paths` so vision models receive diagram evidence even when the
/// workflow only called `assist.document_text`.
fn attach_sparse_page_images(
    pages: &PageStore,
    images_dir: &Path,
    request_id: u32,
    ctx_idx: usize,
    blob: &mut Value,
    image_paths: &mut Vec<String>,
    attached_pages: &mut BTreeSet<(String, u32)>,
) {
    if !pages.available() {
        return;
    }
    let Some(doc_title) = blob
        .get("document")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return;
    };
    let Some(text) = blob.get("text").and_then(Value::as_str) else {
        return;
    };
    let sparse = documents::sparse_pages_in_text(text);
    if sparse.is_empty() {
        return;
    }
    if std::fs::create_dir_all(images_dir).is_err() {
        return;
    }
    let mut rendered_refs = Vec::new();
    for page in sparse.into_iter().take(MAX_AUTO_SPARSE_IMAGES) {
        if !attached_pages.insert((doc_title.clone(), page)) {
            continue;
        }
        let Ok(png_bytes) = pages.render_page_png(&doc_title, page) else {
            continue;
        };
        let filename = format!("req-{request_id}-ctx-{ctx_idx}-page-{page}.png");
        let path = images_dir.join(filename);
        if std::fs::write(&path, &png_bytes).is_err() {
            continue;
        }
        let path_str = path.to_string_lossy().into_owned();
        rendered_refs.push(json!({
            "page": page,
            "image_path": path_str,
        }));
        image_paths.push(path_str);
    }
    if !rendered_refs.is_empty()
        && let Some(map) = blob.as_object_mut()
    {
        map.insert("rendered_sparse_pages".into(), Value::Array(rendered_refs));
    }
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

fn write_atomic_json<T: Serialize>(path: &Path, value: &T) -> Result<(), String> {
    let tmp = path.with_extension("json.new");
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::write(&tmp, bytes).map_err(|e| format!("{}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("{}: {e}", path.display()))
}

/// Load a shipped or user-installed WASM workflow bundle by id.
pub fn load_installed_bundle(id: &str) -> Result<Bundle, String> {
    let listed = workflow::load::host();
    let found = listed
        .iter()
        .find(|item| item.id == id)
        .ok_or_else(|| format!("workflow {id} is not installed"))?;
    if !found.why_not.is_empty() {
        return Err(format!("{id} cannot run: {}", found.why_not.join("; ")));
    }
    let loaded = found
        .loaded
        .clone()
        .ok_or_else(|| format!("workflow {id} did not load"))?;
    let own = sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| {
            workflow::load::user_folder(&dirs.config)
                .join(id)
                .join(workflow::plugin::HARNESSES_FOLDER)
        })
        .filter(|folder| folder.is_dir());
    Bundle::load(loaded, own.as_deref())
}

/// In-memory [`WorkflowDriver`] for live/headless [`sparksmith_automation::Session`]
/// instances (used by `sparksmith mcp` and `sparksmith stdio`).
pub struct SessionWorkflowDriver {
    runs: BTreeMap<String, ExternalDriver>,
    custom_bundles: BTreeMap<String, Bundle>,
    images_root: PathBuf,
}

impl Default for SessionWorkflowDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionWorkflowDriver {
    /// Create a driver backed by the host's installed WASM workflows and a
    /// temporary images directory for extracted datasheet page renders.
    pub fn new() -> Self {
        let seq = NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed);
        let images_root = std::env::temp_dir().join(format!(
            "sparksmith-workflow-driver-{}-{seq}",
            std::process::id()
        ));
        Self {
            runs: BTreeMap::new(),
            custom_bundles: BTreeMap::new(),
            images_root,
        }
    }

    /// Create a driver pre-populated with explicit bundles (useful in tests or
    /// custom hosts that supply bundles directly).
    pub fn with_bundles(bundles: impl IntoIterator<Item = Bundle>) -> Self {
        let mut driver = Self::new();
        for bundle in bundles {
            driver
                .custom_bundles
                .insert(bundle.loaded.workflow.id.clone(), bundle);
        }
        driver
    }

    fn resolve_bundle(&self, id: &str) -> Result<Bundle, String> {
        if let Some(bundle) = self.custom_bundles.get(id) {
            return Ok(bundle.clone());
        }
        load_installed_bundle(id)
    }
}

fn driver_refused(code: &str, message: String) -> sparksmith_automation::Error {
    sparksmith_automation::Error::refused(Box::new(sparksmith_automation::front::Error {
        code: code.to_owned(),
        message,
        ..sparksmith_automation::front::Error::default()
    }))
}

impl WorkflowDriver for SessionWorkflowDriver {
    fn start(
        &mut self,
        session: &mut sparksmith_automation::Session,
        grant: &Grant,
        params: WorkflowStartParams,
    ) -> sparksmith_automation::Result<Value> {
        let bundle = self
            .resolve_bundle(&params.workflow)
            .map_err(|why| driver_refused("assist.workflow_start", why))?;
        let mut config = ExternalStart::new(bundle, params.inputs);
        config.harness = params.harness;
        config.accept_recommended = params.accept_recommended;
        config.images_dir = Some(
            self.images_root
                .join(format!("run-{}", self.runs.len() + 1)),
        );
        let driver = ExternalDriver::start(config, session, grant)
            .map_err(|why| driver_refused("assist.workflow_start", why))?;
        let reply = serde_json::to_value(driver.outcome())?;
        self.runs.insert(driver.run_id().to_owned(), driver);
        Ok(reply)
    }

    fn submit(
        &mut self,
        session: &mut sparksmith_automation::Session,
        grant: &Grant,
        params: WorkflowSubmitParams,
    ) -> sparksmith_automation::Result<Value> {
        let run_id = params.run_id.clone();
        let driver = self.runs.get_mut(&run_id).ok_or_else(|| {
            driver_refused(
                "assist.unknown_run",
                format!("no active workflow run with id {run_id:?}"),
            )
        })?;
        let outcome = driver
            .submit(SubmitAnswer::from(params), session, grant)
            .map_err(|why| driver_refused("assist.workflow_submit", why))?;
        Ok(serde_json::to_value(outcome)?)
    }

    fn status(&self, params: &WorkflowStatusParams) -> sparksmith_automation::Result<Value> {
        let driver = self.runs.get(&params.run_id).ok_or_else(|| {
            driver_refused(
                "assist.unknown_run",
                format!("no active workflow run with id {:?}", params.run_id),
            )
        })?;
        Ok(serde_json::to_value(driver.outcome())?)
    }
}

fn sha256_path(path: &Path) -> Option<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(&bytes);
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod actor_tests {
    use super::{is_recoverable_limit_error, normalize_external_actor};

    #[test]
    fn rc3_recoverable_limit_error_detects_work_limit_and_fuel() {
        assert!(is_recoverable_limit_error(
            "The generator did not finish within its work limit."
        ));
        assert!(is_recoverable_limit_error("wasm trapped: out of fuel"));
        assert!(!is_recoverable_limit_error("malformed request"));
    }

    #[test]
    fn d3_external_driver_actor_defaults_to_agent_and_rejects_unknown() {
        assert_eq!(normalize_external_actor(None).as_deref(), Ok("agent"));
        assert_eq!(normalize_external_actor(Some("")).as_deref(), Ok("agent"));
        assert_eq!(
            normalize_external_actor(Some("agent")).as_deref(),
            Ok("agent")
        );
        assert_eq!(
            normalize_external_actor(Some("person")).as_deref(),
            Ok("person")
        );
        assert!(normalize_external_actor(Some("admin")).is_err());
    }
}
