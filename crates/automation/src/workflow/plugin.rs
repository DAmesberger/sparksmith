//! What makes a workflow folder a harness plugin (`docs/decision-engine.md`):
//! the manifest's plugin fields ([`ModuleRef`], [`DecisionKind`], the
//! harness list and its fallback, and what it contributes to the app
//! ([`Contribution`]), on [`super::Workflow`]) and the files of a harness: `harness.json` ([`HarnessFile`]), `policies.json`
//! ([`Policies`]) and `results.json` ([`Results`]).
//!
//! ```text
//! <id>/
//!   workflow.json            the manifest
//!   <id>.wasm                the module (capability `step`); absent: the shipped `steps` module
//!   method.md
//!   harnesses/<name>/        one per tuned harness
//!     harness.json  policies.json  prompts/*.md  schemas/*.json  examples/*.json  results.json
//!   data/                    what every harness shares: maps, rule templates, items/*.json
//! ```
//!
//! A harness is data only. It says which models it is for; nothing here
//! reads a model's name for anything but that exact comparison
//! ([`select`]). "Tuned" is a measurement: a harness counts as tuned for a
//! model only while its `results.json` names that model and the digest of
//! the files beside it ([`harness_digest`], [`standing`]).
use super::{MAX_TITLE, Problem, problem, text_rule, valid_profile_name};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

/// The one format of the harness files until the first release.
pub const HARNESS_FORMAT: u32 = 1;
/// A harness's folder under the plugin's.
pub const HARNESSES_FOLDER: &str = "harnesses";
pub const HARNESS_FILE: &str = "harness.json";
pub const POLICIES_FILE: &str = "policies.json";
pub const RESULTS_FILE: &str = "results.json";
/// The folder of what every harness of a plugin shares.
pub const DATA_FOLDER: &str = "data";

/// Most harnesses of one plugin.
pub const MAX_HARNESSES: usize = 32;
/// Most decision kinds a plugin declares.
pub const MAX_DECISION_KINDS: usize = 128;
/// Most verifiers of one decision kind.
pub const MAX_VERIFIERS: usize = 16;
/// Most contributions of one plugin.
pub const MAX_CONTRIBUTIONS: usize = 64;
/// Most file extensions or signals of one contribution.
pub const MAX_CONTRIBUTION_LIST: usize = 16;
/// Most model ids one harness lists.
pub const MAX_MODELS: usize = 32;
/// Most read entries a harness lets a model request use.
pub const MAX_TOOLS: usize = 64;
/// Most methods of one policy.
pub const MAX_METHODS: usize = 8;
/// Most samples of one model method (the wire's bound).
pub const MAX_SAMPLES: u32 = sparksmith_generator_abi::step::limits::SAMPLES;
const MAX_NAME: usize = 128;

/// The module that runs a plugin: a file of its folder and its hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModuleRef {
    /// A file directly in the plugin's folder, ending `.wasm`.
    pub file: String,
    /// SHA-256 of the file, 64 lowercase hex digits.
    pub sha256: String,
}

/// One kind of decision a plugin makes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionKind {
    /// `a–z`, `0–9`, `-`, `_`, `.`: `pin.direction`.
    pub kind: String,
    /// What it decides, in a person's words.
    pub title: String,
    /// The verifiers an answer of this kind can be held to, by name;
    /// empty: it has none, and its answers are unverified.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verifiers: Vec<String>,
}

/// What a plugin adds to the app beside its offer in the chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ContributionKind {
    /// A command in the palette and the menus, with a key.
    Command,
    /// A ribbon tool that works on the canvas.
    Tool,
    /// A panel or card beside the canvas: a place its items are drawn in.
    Panel,
    /// A section of the Browser: a place for a tree item.
    Browser,
    /// A check whose findings are listed in Issues.
    Check,
    /// A file kind File › Import and a dropped file offer it for.
    Importer,
    /// A file kind File › Export offers it for.
    Exporter,
    /// A run that starts with a project and waits for signals.
    Resident,
}

/// One thing a plugin contributes. Choosing a command, a tool, an importer
/// or an exporter starts a run, and so does a resident's or a check's
/// signal; the run's `start` event names the contribution (`via`). A
/// panel or a Browser section is a place: an item names it by this id.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Contribution {
    pub kind: ContributionKind,
    /// Its id within the plugin (`a–z`, `0–9`, `-`, `_`, `.`); the
    /// app knows it as `<plugin id>.<id>`.
    pub id: String,
    /// What the menu, the ribbon or the panel's header calls it.
    pub title: String,
    /// The workspace it belongs to (`part`, `schematic`, `pcb`); absent:
    /// every one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// A command's or a tool's default key, as the keymap writes one; the
    /// person may change it, and a key already taken is not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// An importer's or exporter's file extensions, without the dot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions: Vec<String>,
    /// The signals that start a resident run or a check
    /// (`docs/decision-engine.md`, "Signals").
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signals: Vec<String>,
}

fn check_contributions(contributes: &[Contribution], out: &mut Vec<Problem>) {
    if contributes.len() > MAX_CONTRIBUTIONS {
        out.push(problem(
            "/contributes",
            format!("at most {MAX_CONTRIBUTIONS} contributions"),
        ));
    }
    for (n, c) in contributes.iter().enumerate() {
        let at = format!("/contributes/{n}");
        if !name_ok(&c.id) || contributes[..n].iter().any(|o| o.id == c.id) {
            out.push(problem(
                format!("{at}/id"),
                "give each contribution its own id of a–z, 0–9, '-', '_' and '.'",
            ));
        }
        text_rule(out, &format!("{at}/title"), &c.title, MAX_TITLE);
        if c.workspace
            .as_deref()
            .is_some_and(|w| !["part", "schematic", "pcb"].contains(&w))
        {
            out.push(problem(
                format!("{at}/workspace"),
                "name part, schematic or pcb",
            ));
        }
        let files = matches!(
            c.kind,
            ContributionKind::Importer | ContributionKind::Exporter
        );
        let wakes = matches!(c.kind, ContributionKind::Resident | ContributionKind::Check);
        let keyed = matches!(c.kind, ContributionKind::Command | ContributionKind::Tool);
        let plain = |list: &[String]| {
            list.len() <= MAX_CONTRIBUTION_LIST && list.iter().all(|x| name_ok(x))
        };
        if files == c.extensions.is_empty() || !plain(&c.extensions) {
            out.push(problem(
                format!("{at}/extensions"),
                "an importer or exporter, and nothing else, names its file extensions without the dot",
            ));
        }
        if wakes == c.signals.is_empty() || !plain(&c.signals) {
            out.push(problem(
                format!("{at}/signals"),
                "a resident run or a check, and nothing else, names the signals that start it",
            ));
        }
        if c.key
            .as_deref()
            .is_some_and(|k| !keyed || k.trim().is_empty() || k.len() > MAX_NAME)
        {
            out.push(problem(
                format!("{at}/key"),
                "only a command or a tool has a key",
            ));
        }
    }
}

fn hex64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn name_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_NAME
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// The manifest's plugin fields, checked: the module, the decision kinds,
/// the harness names and the fallback.
pub(super) fn check_manifest(workflow: &super::Workflow, out: &mut Vec<Problem>) {
    if let Some(module) = &workflow.module {
        let plain = module.file.len() <= MAX_NAME
            && module
                .file
                .strip_suffix(".wasm")
                .is_some_and(|stem| name_ok(stem) && !stem.starts_with('.'));
        if !plain {
            out.push(problem(
                "/module/file",
                "name a .wasm file directly in the workflow's folder (a–z, 0–9, '-', '_', '.')",
            ));
        }
        if !hex64(&module.sha256) {
            out.push(problem(
                "/module/sha256",
                "give the file's SHA-256 as 64 lowercase hex digits",
            ));
        }
        if !workflow.steps.is_empty() || !workflow.outputs.is_empty() {
            out.push(problem(
                "/module",
                "a workflow with a module has no steps and no outputs: its module is its logic",
            ));
        }
        if workflow.harnesses.is_empty() {
            out.push(problem(
                "/harnesses",
                "a workflow with a module lists at least one harness: its prompts and policies are a harness's files",
            ));
        }
    }
    check_contributions(&workflow.contributes, out);
    if workflow.decisions.len() > MAX_DECISION_KINDS {
        out.push(problem(
            "/decisions",
            format!("at most {MAX_DECISION_KINDS} decision kinds"),
        ));
    }
    for (n, decision) in workflow.decisions.iter().enumerate() {
        let at = format!("/decisions/{n}");
        if !name_ok(&decision.kind) {
            out.push(problem(
                format!("{at}/kind"),
                format!("{:?}: use a–z, 0–9, '-', '_' and '.'", decision.kind),
            ));
        }
        if workflow.decisions[..n]
            .iter()
            .any(|d| d.kind == decision.kind)
        {
            out.push(problem(
                format!("{at}/kind"),
                format!("{} is declared twice", decision.kind),
            ));
        }
        text_rule(out, &format!("{at}/title"), &decision.title, MAX_TITLE);
        if decision.verifiers.len() > MAX_VERIFIERS
            || decision.verifiers.iter().any(|v| !name_ok(v))
        {
            out.push(problem(
                format!("{at}/verifiers"),
                format!("at most {MAX_VERIFIERS} names of a–z, 0–9, '-', '_' and '.'"),
            ));
        }
    }
    if workflow.harnesses.len() > MAX_HARNESSES {
        out.push(problem(
            "/harnesses",
            format!("at most {MAX_HARNESSES} harnesses"),
        ));
    }
    for (n, name) in workflow.harnesses.iter().enumerate() {
        if !valid_profile_name(name) {
            out.push(problem(
                format!("/harnesses/{n}"),
                format!("{name:?} is not a harness name (a–z, 0–9, '.', '-', '_')"),
            ));
        }
        if workflow.harnesses[..n].contains(name) {
            out.push(problem(
                format!("/harnesses/{n}"),
                format!("{name} is listed twice"),
            ));
        }
    }
    if let Some(fallback) = &workflow.fallback
        && !workflow.harnesses.contains(fallback)
    {
        out.push(problem(
            "/fallback",
            format!("{fallback} is not one of this workflow's harnesses"),
        ));
    }
    if !workflow.harnesses.is_empty() && workflow.harness_profile.is_some() {
        out.push(problem(
            "/harness_profile",
            "a workflow with harnesses names no harness profile: each harness carries its own loop settings",
        ));
    }
}

/// `harnesses/<name>/harness.json`: which models a harness is for, and the
/// loop's settings while it runs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessFile {
    pub format: u32,
    /// The folder's name.
    pub name: String,
    /// What the card and Settings call it: the model it was made for.
    pub title: String,
    /// The exact model ids this harness is for.
    pub models: Vec<String>,
    /// The read entries a model request of this harness may use as tools.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<String>,
    /// The loop's settings: the object a harness profile
    /// (`library/assist/harness/*.json`) holds, read and checked by the
    /// loop when a run starts.
    #[serde(rename = "loop")]
    pub loop_settings: Value,
}

impl HarnessFile {
    /// Read and check `harness.json`'s text; `origin` names it in errors.
    pub fn parse(text: &str, origin: &str) -> Result<Self, String> {
        let file: Self =
            serde_json::from_str(text).map_err(|e| format!("harness {origin}: {e}"))?;
        let mut out = Vec::new();
        if file.format != HARNESS_FORMAT {
            out.push(problem(
                "/format",
                format!(
                    "format {} is not supported (this version reads format {HARNESS_FORMAT})",
                    file.format
                ),
            ));
        }
        if !valid_profile_name(&file.name) {
            out.push(problem("/name", "use a–z, 0–9, '.', '-' or '_'"));
        }
        text_rule(&mut out, "/title", &file.title, MAX_TITLE);
        if file.models.len() > MAX_MODELS
            || file
                .models
                .iter()
                .any(|m| m.trim().is_empty() || m.len() > 200)
        {
            out.push(problem(
                "/models",
                format!("at most {MAX_MODELS} model ids, none empty or over 200 bytes"),
            ));
        }
        if file.tools.len() > MAX_TOOLS
            || file.tools.iter().any(|t| !name_ok(t) || !t.contains('.'))
        {
            out.push(problem(
                "/tools",
                format!("at most {MAX_TOOLS} entry names such as assist.document_text"),
            ));
        }
        if !file.loop_settings.is_object() {
            out.push(problem("/loop", "give the loop's settings as an object"));
        }
        listed(out, &format!("harness {origin}"))?;
        Ok(file)
    }
}

fn listed(problems: Vec<Problem>, what: &str) -> Result<(), String> {
    if problems.is_empty() {
        return Ok(());
    }
    let list: Vec<String> = problems.iter().map(Problem::to_string).collect();
    Err(format!("{what}: {}", list.join("; ")))
}

/// How much one model request reasons: the harness picks it per step, and
/// each connection turns it into its own server's request fields.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Reasoning {
    Off,
    Low,
    Medium,
    High,
}

impl Reasoning {
    pub const ALL: [Self; 4] = [Self::Off, Self::Low, Self::Medium, Self::High];

    /// The level's word, as files write it.
    pub fn word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// The level a word names.
    pub fn parse(word: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|l| l.word() == word)
    }
}

/// One way a decision may be answered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Method {
    /// A rule of the module, or a map of the bundle's data, by id.
    Rule(String),
    /// An engine entry that answers exactly.
    Check(String),
    /// A generator makes a candidate and a verifier compares it with the
    /// source.
    Generate { generator: String, verify: String },
    /// The run's model, with a schema. `samples` above 1 is a vote:
    /// `agree` of them must give the same answer.
    Model {
        prompt: String,
        schema: String,
        #[serde(default = "one")]
        samples: u32,
        /// How many samples must agree; absent: all of them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agree: Option<u32>,
        /// Whether the request may use the harness's read entries.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tools: bool,
        /// How much this step's requests reason; absent: the harness
        /// loop's level, else the connection's default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<Reasoning>,
    },
    /// A card.
    Person,
}

fn one() -> u32 {
    1
}

/// What an answer no verifier passed does. The plugin's own policy: the
/// host only offers the means (the ledger's status; the engine's marks).
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Unverified {
    /// The run goes on; the answer is listed as unverified.
    #[default]
    Mark,
    /// The person is asked before the run goes on.
    Ask,
    /// The run goes on and the plugin sets the engine's own mark that
    /// blocks publishing, where the kind has one.
    Block,
}

/// How the person is asked about decisions of one kind.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Batch {
    /// One card per decision.
    #[default]
    Each,
    /// One card for the decisions of this kind that are open together.
    Kind,
}

/// The policy of one decision kind: the methods in order, the verifiers
/// that let an answer pass, and what happens to one that does not.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    pub methods: Vec<Method>,
    /// Verifiers of the kind that must all pass; empty: none is asked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass: Vec<String>,
    #[serde(default)]
    pub unverified: Unverified,
    #[serde(default)]
    pub batch: Batch,
    /// Attempts with a method before the next is tried, from 1.
    #[serde(default = "one")]
    pub attempts: u32,
}

/// `harnesses/<name>/policies.json`: integers and text only, because the
/// module gets it as canonical JSON ([`Policies::canonical`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Policies {
    pub format: u32,
    /// Decision kind → its policy.
    pub decisions: BTreeMap<String, Policy>,
}

impl Policies {
    /// Read and check `policies.json`'s text against the manifest's
    /// decision kinds; `origin` names it in errors.
    pub fn parse(text: &str, kinds: &[DecisionKind], origin: &str) -> Result<Self, String> {
        let policies: Self =
            serde_json::from_str(text).map_err(|e| format!("policies {origin}: {e}"))?;
        let mut out = Vec::new();
        if policies.format != HARNESS_FORMAT {
            out.push(problem(
                "/format",
                format!(
                    "format {} is not supported (this version reads format {HARNESS_FORMAT})",
                    policies.format
                ),
            ));
        }
        for (kind, policy) in &policies.decisions {
            let at = format!("/decisions/{kind}");
            let Some(declared) = kinds.iter().find(|k| &k.kind == kind) else {
                out.push(problem(
                    &at,
                    "the workflow declares no decision kind of this name",
                ));
                continue;
            };
            if policy.methods.is_empty() || policy.methods.len() > MAX_METHODS {
                out.push(problem(
                    format!("{at}/methods"),
                    format!("give 1 to {MAX_METHODS} methods"),
                ));
            }
            for (n, method) in policy.methods.iter().enumerate() {
                let at = format!("{at}/methods/{n}");
                match method {
                    Method::Rule(name) | Method::Check(name) if !name_ok(name) => {
                        out.push(problem(&at, format!("{name:?} is not a name")));
                    }
                    Method::Generate { generator, verify }
                        if !name_ok(generator) || !name_ok(verify) =>
                    {
                        out.push(problem(&at, "name the generator and the verifier"));
                    }
                    Method::Model {
                        prompt,
                        schema,
                        samples,
                        agree,
                        ..
                    } => {
                        if !name_ok(prompt) || !name_ok(schema) {
                            out.push(problem(&at, "name the prompt and the schema"));
                        }
                        if !(1..=MAX_SAMPLES).contains(samples) {
                            out.push(problem(
                                format!("{at}/samples"),
                                format!("from 1 to {MAX_SAMPLES}"),
                            ));
                        }
                        if agree.is_some_and(|a| a == 0 || a > *samples) {
                            out.push(problem(
                                format!("{at}/agree"),
                                "from 1 to the number of samples",
                            ));
                        }
                    }
                    _ => {}
                }
            }
            if let Some(unknown) = policy.pass.iter().find(|v| !declared.verifiers.contains(v)) {
                out.push(problem(
                    format!("{at}/pass"),
                    format!("{unknown} is not a verifier the workflow declares for {kind}"),
                ));
            }
            if !(1..=10).contains(&policy.attempts) {
                out.push(problem(format!("{at}/attempts"), "from 1 to 10"));
            }
        }
        listed(out, &format!("policies {origin}"))?;
        Ok(policies)
    }

    /// The policies as the module gets them in its `start` event:
    /// canonical JSON text.
    pub fn canonical(&self) -> Result<String, String> {
        let bytes = sparksmith_generator_abi::codec::encode(self).map_err(|e| e.to_string())?;
        String::from_utf8(bytes).map_err(|e| e.to_string())
    }
}

/// How often answers of one decision kind came out, over a corpus.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct KindScore {
    pub right: u32,
    pub wrong: u32,
    /// Handed to the person.
    pub person: u32,
    pub unverified: u32,
    /// The model requests and tokens the run's measurement gives this
    /// kind's decisions (every decision of the kind, with a truth or not).
    #[serde(default)]
    pub requests: u32,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
}

/// Cases of one split and how many came out right in every decision.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct SplitScore {
    pub cases: u32,
    pub right: u32,
}

/// Medians per case.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct Medians {
    pub requests: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub seconds: u32,
}

/// `harnesses/<name>/results.json`: what the evaluation runner measured
/// for one harness on one model. Written by the runner only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Results {
    pub format: u32,
    /// The harness's name.
    pub harness: String,
    /// The exact model id it ran on.
    pub model: String,
    /// What the connection declared for the model.
    pub context_tokens: u64,
    pub vision: bool,
    /// [`harness_digest`] of the harness's files as they were measured.
    pub harness_digest: String,
    /// SHA-256 of the module that ran (the shipped `steps` module's for a
    /// workflow without one of its own).
    pub module_sha256: String,
    /// The corpus's id and digest.
    pub corpus: String,
    /// The day it was measured, `YYYY-MM-DD`.
    pub measured: String,
    /// Decision kind → counts over the `dev` and `held` cases.
    pub kinds: BTreeMap<String, KindScore>,
    pub dev: SplitScore,
    /// The held-out cases: totals only, by the runner's rule.
    pub held: SplitScore,
    pub medians: Medians,
    /// The same medians by the path a case took, where the plugin names
    /// paths (part design: `generator`, `from-scratch`, `reused`), with
    /// the cases that took each.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub branches: BTreeMap<String, BranchScore>,
}

/// What the cases of one path cost.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(deny_unknown_fields)]
pub struct BranchScore {
    pub cases: u32,
    pub medians: Medians,
}

impl Results {
    /// Read and check `results.json`'s text; `origin` names it in errors.
    pub fn parse(text: &str, origin: &str) -> Result<Self, String> {
        let results: Self =
            serde_json::from_str(text).map_err(|e| format!("results {origin}: {e}"))?;
        let mut out = Vec::new();
        if results.format != HARNESS_FORMAT {
            out.push(problem("/format", "is not a format this version reads"));
        }
        if results.model.trim().is_empty() || results.model.len() > 200 {
            out.push(problem("/model", "give the model id"));
        }
        if !results
            .harness_digest
            .strip_prefix("sha256:")
            .is_some_and(hex64)
        {
            out.push(problem("/harness_digest", "give sha256: and 64 hex digits"));
        }
        if !hex64(&results.module_sha256) {
            out.push(problem("/module_sha256", "give 64 lowercase hex digits"));
        }
        let day = results.measured.as_bytes();
        let dated = day.len() == 10
            && day.iter().enumerate().all(|(k, b)| {
                if k == 4 || k == 7 {
                    *b == b'-'
                } else {
                    b.is_ascii_digit()
                }
            });
        if !dated {
            out.push(problem("/measured", "give the day as YYYY-MM-DD"));
        }
        for (split, score) in [("dev", results.dev), ("held", results.held)] {
            if score.right > score.cases {
                out.push(problem(
                    format!("/{split}"),
                    "more cases right than there are cases",
                ));
            }
        }
        listed(out, &format!("results {origin}"))?;
        Ok(results)
    }
}

/// `sha256:` over a harness's files, each preceded by its path within the
/// harness folder (with `/`) and its length, in path order; `results.json`
/// is left out, so writing the results does not change what they name.
pub fn harness_digest(files: &[(String, Vec<u8>)]) -> String {
    let mut sorted: Vec<&(String, Vec<u8>)> = files
        .iter()
        .filter(|(path, _)| path != RESULTS_FILE)
        .collect();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut hash = Sha256::new();
    for (path, bytes) in sorted {
        hash.update(path.as_bytes());
        hash.update([0]);
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256:{hex}")
}

/// Whether a harness may be called tuned for a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// Measured on this model with exactly these files and this module.
    Tuned,
    /// Measured, but a file or the module changed since.
    Changed,
    /// No results for this model.
    Unmeasured,
}

/// The standing of a harness for `model`: `digest` is [`harness_digest`]
/// of its files now, `module_sha256` the module that would run.
pub fn standing(
    results: Option<&Results>,
    model: &str,
    digest: &str,
    module_sha256: &str,
) -> Standing {
    match results {
        Some(r) if r.model == model => {
            if r.harness_digest == digest && r.module_sha256 == module_sha256 {
                Standing::Tuned
            } else {
                Standing::Changed
            }
        }
        _ => Standing::Unmeasured,
    }
}

/// The harness a run on `model` takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Selected<'a> {
    /// The person named this harness for the connection.
    Named(&'a str),
    /// A harness that lists the model's exact id.
    Listed(&'a str),
    /// No harness lists the model: the plugin's fallback, with a warning.
    Fallback(&'a str),
    /// No harness lists the model and the plugin names no fallback: the
    /// app's generic default, with a warning. That is the loop settings
    /// the app ships for any model, with the prompts, schemas and policies
    /// of the first harness the manifest lists; a workflow without
    /// harnesses runs on the app's default alone.
    Generic,
}

impl Selected<'_> {
    /// The run is offered with the warning that the plugin is not tuned
    /// for this model.
    pub fn warns(self) -> bool {
        matches!(self, Self::Fallback(_) | Self::Generic)
    }
}

/// Choose among `harnesses` (a person's own first, then the shipped, in
/// that order) for `model`: the one the person `named` for the connection
/// when it exists, else the first that lists the model's exact id, else
/// the `fallback`, else the app's generic default. A run is never refused
/// for its model. Nothing is read from a model's name but that equality.
pub fn select<'a>(
    harnesses: &'a [HarnessFile],
    model: &str,
    named: Option<&str>,
    fallback: Option<&str>,
) -> Selected<'a> {
    let find = |name: &str| harnesses.iter().find(|h| h.name == name);
    if let Some(harness) = named.and_then(find) {
        return Selected::Named(&harness.name);
    }
    if let Some(harness) = harnesses
        .iter()
        .find(|h| h.models.iter().any(|m| m == model))
    {
        return Selected::Listed(&harness.name);
    }
    match fallback.and_then(find) {
        Some(harness) => Selected::Fallback(&harness.name),
        None => Selected::Generic,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{WORKFLOW_FILE, Workflow};
    use serde_json::json;
    use std::path::Path;

    type Fallible = std::result::Result<(), Box<dyn std::error::Error>>;

    /// The shipped datasheet workflow's manifest with `edit` applied.
    fn manifest(edit: impl FnOnce(&mut Value)) -> Result<Result<Workflow, String>, std::io::Error> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../crates/automation/tests/fixtures/workflows/test-step-runner")
            .join(WORKFLOW_FILE);
        let mut value: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        if let Some(map) = value.as_object_mut() {
            map.remove("harness_profile");
        }
        edit(&mut value);
        Ok(Workflow::parse(&value.to_string(), "edited"))
    }

    fn kinds() -> Value {
        json!([
            {"kind": "pin.direction", "title": "A pin function's direction",
             "verifiers": ["direction-against-table"]},
            {"kind": "marking.text", "title": "The marking's text"}
        ])
    }

    fn harness(name: &str, models: &[&str]) -> Result<HarnessFile, String> {
        HarnessFile::parse(
            &json!({"format": 1, "name": name, "title": "A model", "models": models,
                "tools": ["assist.document_text", "assist.document_page"],
                "loop": {"recover": {"repeat_limit": 3}}})
            .to_string(),
            name,
        )
    }

    #[test]
    fn a_workflow_names_its_harnesses_its_fallback_and_its_decision_kinds() -> Fallible {
        let plugin = manifest(|v| {
            v["harnesses"] = json!(["small-local", "large"]);
            v["fallback"] = json!("small-local");
            v["decisions"] = kinds();
        })??;
        assert_eq!(plugin.harnesses, ["small-local", "large"]);
        assert_eq!(plugin.fallback.as_deref(), Some("small-local"));
        assert_eq!(plugin.decisions[1].verifiers, Vec::<String>::new());
        // Without a module the shipped steps module runs its steps.
        assert!(plugin.module.is_none() && !plugin.steps.is_empty());

        for (edit, at) in [
            (
                json!({"fallback": "other", "harnesses": ["large"]}),
                "/fallback",
            ),
            (json!({"harnesses": ["large", "large"]}), "/harnesses/1"),
            (
                json!({"harnesses": ["large"], "harness_profile": "datasheet"}),
                "/harness_profile",
            ),
            (
                json!({"decisions": [{"kind": "Pin Direction", "title": "x"}]}),
                "/decisions/0/kind",
            ),
            (
                json!({"module": {"file": "../x.wasm", "sha256": "00"}}),
                "/module/file",
            ),
        ] {
            let refused = manifest(|v| {
                for (key, value) in edit.as_object().into_iter().flatten() {
                    v[key.as_str()] = value.clone();
                }
            })?;
            assert!(
                refused.as_ref().err().is_some_and(|why| why.contains(at)),
                "{at}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_workflow_with_a_module_has_no_steps_and_starts_from_all_its_inputs() -> Fallible {
        let module = json!({"file": "part-design.wasm", "sha256": "a".repeat(64)});
        let with_steps = manifest(|v| v["module"] = module.clone())?;
        assert!(
            with_steps.err().is_some_and(|why| why.contains("no steps")),
            "a module beside steps"
        );
        let bare = |v: &mut Value| {
            v["module"] = module.clone();
            if let Some(map) = v.as_object_mut() {
                map.remove("steps");
                map.remove("outputs");
            }
        };
        // Its prompts and policies are a harness's files, so it has one.
        let without = manifest(bare)?;
        assert!(without.err().is_some_and(|why| why.contains("/harnesses")));
        let plugin = manifest(|v| {
            bare(v);
            v["harnesses"] = json!(["small-local"]);
        })??;
        assert!(plugin.steps.is_empty());
        assert_eq!(plugin.start_inputs(), ["datasheets", "notes", "part"]);
        Ok(())
    }

    #[test]
    fn a_workflow_says_what_it_contributes_to_the_app() -> Fallible {
        let contributes = json!([
            {"kind": "command", "id": "renumber", "title": "Renumber designators",
             "workspace": "schematic", "key": "Ctrl+Alt+R"},
            {"kind": "tool", "id": "teardrops", "title": "Teardrops", "workspace": "pcb"},
            {"kind": "panel", "id": "budget", "title": "Power budget"},
            {"kind": "browser", "id": "rails", "title": "Supply rails"},
            {"kind": "check", "id": "decoupling", "title": "Decoupling", "signals": ["changed"]},
            {"kind": "importer", "id": "netlist", "title": "Netlist", "extensions": ["net"]},
            {"kind": "exporter", "id": "pick-place", "title": "Pick and place",
             "extensions": ["csv"]},
            {"kind": "resident", "id": "watch", "title": "Watch", "signals": ["selection"]}
        ]);
        let plugin = manifest(|v| v["contributes"] = contributes.clone())??;
        assert_eq!(plugin.contributes.len(), 8);
        assert_eq!(plugin.contributes[0].kind, ContributionKind::Command);
        for (n, field, value, at) in [
            (0, "id", json!("teardrops"), "/contributes/1/id"),
            (0, "workspace", json!("layout"), "/contributes/0/workspace"),
            (2, "key", json!("P"), "/contributes/2/key"),
            (5, "extensions", json!([]), "/contributes/5/extensions"),
            (0, "extensions", json!(["x"]), "/contributes/0/extensions"),
            (7, "signals", json!([]), "/contributes/7/signals"),
            (1, "signals", json!(["selection"]), "/contributes/1/signals"),
            (3, "kind", json!("widget"), "widget"),
        ] {
            let refused = manifest(|v| {
                v["contributes"] = contributes.clone();
                v["contributes"][n][field] = value.clone();
            })?;
            assert!(
                refused.as_ref().err().is_some_and(|why| why.contains(at)),
                "{at}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_harness_file_lists_exact_model_ids_and_is_checked() -> Fallible {
        let file = harness("small-local", &["vendor/Model-A"])?;
        assert_eq!(file.models, ["vendor/Model-A"]);
        assert!(file.loop_settings.is_object());
        for (edit, at) in [
            (json!({"format": 2}), "/format"),
            (json!({"name": "Small Local"}), "/name"),
            (json!({"models": [""]}), "/models"),
            (json!({"tools": ["document_text"]}), "/tools"),
            (json!({"loop": 3}), "/loop"),
        ] {
            let mut value =
                json!({"format": 1, "name": "h", "title": "T", "models": ["m"], "loop": {}});
            for (key, v) in edit.as_object().into_iter().flatten() {
                value[key.as_str()] = v.clone();
            }
            let refused = HarnessFile::parse(&value.to_string(), "h");
            assert!(
                refused.as_ref().err().is_some_and(|w| w.contains(at)),
                "{at}: {refused:?}"
            );
        }
        // An unknown field is refused by name.
        let unknown = HarnessFile::parse(
            &json!({"format": 1, "name": "h", "title": "T", "models": [], "loop": {}, "sends": []})
                .to_string(),
            "h",
        );
        assert!(unknown.err().is_some_and(|w| w.contains("sends")));
        Ok(())
    }

    #[test]
    fn policies_are_held_to_the_declared_kinds_and_reach_the_module_canonical() -> Fallible {
        let kinds: Vec<DecisionKind> = serde_json::from_value(kinds())?;
        let text = json!({"format": 1, "decisions": {
            "pin.direction": {
                "methods": [{"rule": "type-code-map"},
                            {"model": {"prompt": "pin-direction", "schema": "direction", "samples": 3, "agree": 2}},
                            "person"],
                "pass": ["direction-against-table"],
                "batch": "kind"},
            "marking.text": {"methods": [{"model": {"prompt": "marking", "schema": "marking"}}],
                "unverified": "ask"}}})
        .to_string();
        let policies = Policies::parse(&text, &kinds, "small-local")?;
        let direction = &policies.decisions["pin.direction"];
        assert_eq!(direction.methods.len(), 3);
        assert_eq!(direction.methods[2], Method::Person);
        assert_eq!(direction.unverified, Unverified::Mark);
        assert_eq!(
            policies.decisions["marking.text"].unverified,
            Unverified::Ask
        );
        // Canonical: sorted keys, no spaces, integers only; it reads back.
        let canonical = policies.canonical()?;
        assert!(!canonical.contains(' ') && canonical.starts_with("{\"decisions\":"));
        let back: Policies = serde_json::from_str(&canonical)?;
        assert_eq!(back, policies);

        for (kind, policy, at) in [
            (
                "pin.speed",
                json!({"methods": ["person"]}),
                "/decisions/pin.speed",
            ),
            ("pin.direction", json!({"methods": []}), "/methods"),
            (
                "pin.direction",
                json!({"methods": ["person"], "pass": ["other"]}),
                "/pass",
            ),
            (
                "pin.direction",
                json!({"methods": [{"model": {"prompt": "p", "schema": "s", "samples": 2, "agree": 3}}]}),
                "/agree",
            ),
            (
                "pin.direction",
                json!({"methods": [{"model": {"prompt": "p", "schema": "s", "samples": 0}}]}),
                "/samples",
            ),
        ] {
            let text = json!({"format": 1, "decisions": {kind: policy}}).to_string();
            let refused = Policies::parse(&text, &kinds, "h");
            assert!(
                refused.as_ref().err().is_some_and(|w| w.contains(at)),
                "{at}: {refused:?}"
            );
        }
        // A threshold as a decimal is refused: the module reads integers.
        let float = json!({"format": 1, "decisions": {"pin.direction":
            {"methods": ["person"], "attempts": 1.5}}})
        .to_string();
        assert!(Policies::parse(&float, &kinds, "h").is_err());
        Ok(())
    }

    fn results(model: &str, digest: &str, module: &str) -> Result<Results, String> {
        Results::parse(
            &json!({"format": 1, "harness": "small-local", "model": model,
                "context_tokens": 262_144, "vision": true,
                "harness_digest": digest, "module_sha256": module,
                "corpus": "parts-1 sha256:00", "measured": "2026-11-24",
                "kinds": {"pin.direction": {"right": 268, "wrong": 1, "person": 2, "unverified": 0}},
                "dev": {"cases": 15, "right": 14}, "held": {"cases": 5, "right": 4},
                "medians": {"requests": 20, "input_tokens": 365_000, "output_tokens": 47_000, "seconds": 418},
                "branches": {"generator": {"cases": 12, "medians": {"requests": 14,
                    "input_tokens": 210_000, "output_tokens": 30_000, "seconds": 290}}}})
            .to_string(),
            "small-local",
        )
    }

    #[test]
    fn tuned_is_a_measurement_of_these_files_on_this_model() -> Fallible {
        let files = vec![
            ("policies.json".to_owned(), b"{}".to_vec()),
            ("harness.json".to_owned(), b"{\"format\":1}".to_vec()),
            (
                "prompts/pin-direction.md".to_owned(),
                b"Read the row.".to_vec(),
            ),
        ];
        let digest = harness_digest(&files);
        // The order of the files and the results file do not change it.
        let mut again: Vec<(String, Vec<u8>)> = files.iter().rev().cloned().collect();
        again.push((RESULTS_FILE.to_owned(), b"{\"anything\":1}".to_vec()));
        assert_eq!(harness_digest(&again), digest);
        let module = "b".repeat(64);
        let measured = results("vendor/Model-A", &digest, &module)?;
        assert_eq!(
            standing(Some(&measured), "vendor/Model-A", &digest, &module),
            Standing::Tuned
        );
        // An edited prompt, or another module, and it is no longer tuned.
        let mut edited = files.clone();
        edited[2].1 = b"Read the row twice.".to_vec();
        assert_eq!(
            standing(
                Some(&measured),
                "vendor/Model-A",
                &harness_digest(&edited),
                &module
            ),
            Standing::Changed
        );
        assert_eq!(
            standing(Some(&measured), "vendor/Model-A", &digest, &"c".repeat(64)),
            Standing::Changed
        );
        assert_eq!(
            standing(Some(&measured), "vendor/Model-B", &digest, &module),
            Standing::Unmeasured
        );
        assert_eq!(
            standing(None, "vendor/Model-A", &digest, &module),
            Standing::Unmeasured
        );
        assert!(results("vendor/Model-A", "sha256:xyz", &module).is_err());
        Ok(())
    }

    #[test]
    fn a_run_takes_the_named_harness_the_one_listing_its_model_the_fallback_or_the_generic_default()
    -> Fallible {
        let harnesses = vec![
            harness("mine", &["vendor/Model-A"])?,
            harness(
                "small-local",
                &["vendor/Model-A", "vendor/Model-A-quantised"],
            )?,
            harness("large", &["vendor/Model-L"])?,
        ];
        // The first that lists the exact id: a person's own comes first.
        assert_eq!(
            select(&harnesses, "vendor/Model-A", None, Some("small-local")),
            Selected::Listed("mine")
        );
        assert_eq!(
            select(&harnesses, "vendor/Model-L", None, None),
            Selected::Listed("large")
        );
        // The person names one for the connection.
        assert_eq!(
            select(&harnesses, "vendor/Model-X", Some("large"), None),
            Selected::Named("large")
        );
        // Nothing is read from a name: a near id is another model.
        assert_eq!(
            select(&harnesses, "vendor/model-a", None, Some("small-local")),
            Selected::Fallback("small-local")
        );
        // No model is refused: without a fallback, the app's generic
        // default, and both say so on the card.
        assert_eq!(
            select(&harnesses, "vendor/Model-X", None, None),
            Selected::Generic
        );
        assert_eq!(
            select(&harnesses, "vendor/Model-X", Some("gone"), Some("gone")),
            Selected::Generic
        );
        assert_eq!(select(&[], "vendor/Model-X", None, None), Selected::Generic);
        assert!(Selected::Generic.warns() && Selected::Fallback("small-local").warns());
        assert!(!Selected::Listed("large").warns() && !Selected::Named("large").warns());
        Ok(())
    }
}
