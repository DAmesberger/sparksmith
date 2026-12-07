//! Failure sorting (`docs/decision-engine.md`, "Sorting failures"): every
//! problem an inspected run shows ([`super::inspect::Problem`]: a refused
//! sample, a refused call, a verifier that did not pass, a refused call
//! inside a model request, the plugin's note to a retry, the run's end, a
//! fact of the record's shape) put in a kind by **rules kept as data**, and
//! the kinds counted per model, stage and subject over a folder of runs.
//!
//! **The rules** are `faults.json` files ([`Rules`]): the app's generic
//! ones (`library/assist/faults.json`, what any plugin's host says) and a
//! plugin's own (`data/faults.json` in its bundle, what its verifiers and
//! notes say), the plugin's tried first. A kind matches a problem by where
//! it was seen, its code, what named it (the verifier, the value, the
//! tool) and words of its message; the first kind that matches takes it.
//! A problem no kind takes is `unsorted.<source>` and is listed with an
//! example, so the rules can be extended from what the runs say. A kind may
//! be `ignore`: what it takes is context, not a fault (a note that only
//! repeats the person's choice), and is counted apart.
//!
//! **Nothing is counted twice.** A note or an end whose words repeat a
//! problem already seen in the run (the plugin's note that repeats the
//! refusal it retries after, a failed run's summary that repeats why) is
//! left out.
//!
//! **Made-up values** need a truth: given the bench case's `case.json`, a
//! decision whose value is wrong against it while a verifier passed it is
//! `value.made_up`; wrong with no verifier passing, `value.wrong`.
use super::bench::{Case, holds};
use super::inspect::{Inspection, Problem, Source, excerpt};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The rules' file name, in the app's assist library and in a bundle's
/// `data/`.
pub const RULES_FILE: &str = "faults.json";
/// The largest rules file read.
pub const RULES_BYTES: usize = 1024 * 1024;
/// Most kinds in one rules file, and conditions of one kind.
pub const MAX_KINDS: usize = 512;
pub const MAX_WHEN: usize = 32;
/// Longest text of a rule.
const RULE_TEXT: usize = 256;
/// How deep below the given folder runs are looked for, and how many.
pub const FIND_DEPTH: usize = 8;
pub const MAX_RUNS: usize = 10_000;
/// Most runs named per group.
const RUNS_NAMED: usize = 64;

/// One condition: every field given must hold.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct When {
    pub source: Source,
    /// The problem's code: exact, or a prefix with `*` at the end.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    /// What named it (the verifier, the value, the tool): exact, or a
    /// prefix with `*`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    /// Words of which the message holds at least one (any case).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<String>,
    /// Words the message holds every one of (any case).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<String>,
}

/// A kind of failure.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Kind {
    /// `group.name`, lower case: `schema.extra_field`.
    pub kind: String,
    pub title: String,
    /// What it suggests changing in the harness.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub suggests: String,
    /// What it takes is context, not a fault.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore: bool,
    /// Any of these.
    pub when: Vec<When>,
}

/// A `faults.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub format: u32,
    /// The model request values the plugin fills with what went wrong
    /// before: each is read as a [`Source::Note`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// The run input that names what the run works on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(default)]
    pub kinds: Vec<Kind>,
}

impl Rules {
    /// Read and check a rules file's text.
    pub fn parse(text: &str) -> Result<Self, String> {
        if text.len() > RULES_BYTES {
            return Err(format!("a rules file is at most {RULES_BYTES} bytes"));
        }
        let rules: Self = serde_json::from_str(text).map_err(|e| e.to_string())?;
        rules.check()?;
        Ok(rules)
    }

    /// Read and check the rules file at `path`.
    pub fn read(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.len() > RULES_BYTES as u64 {
            return Err(format!(
                "{}: a rules file is at most {RULES_BYTES} bytes",
                path.display()
            ));
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        Self::parse(&text).map_err(|why| format!("{}: {why}", path.display()))
    }

    fn check(&self) -> Result<(), String> {
        if self.format != 1 {
            return Err(format!(
                "format {} is not one this build reads (1)",
                self.format
            ));
        }
        if self.kinds.len() > MAX_KINDS {
            return Err(format!("at most {MAX_KINDS} kinds"));
        }
        let mut seen = BTreeSet::new();
        for kind in &self.kinds {
            let plain = !kind.kind.is_empty()
                && kind.kind.len() <= 64
                && kind.kind.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                });
            if !plain {
                return Err(format!(
                    "kind {:?}: an id is 1 to 64 lower-case letters, digits, '.', '_' and '-'",
                    kind.kind
                ));
            }
            if !seen.insert(kind.kind.as_str()) {
                return Err(format!("kind {} is given twice", kind.kind));
            }
            if kind.when.is_empty() || kind.when.len() > MAX_WHEN {
                return Err(format!(
                    "kind {}: 1 to {MAX_WHEN} conditions in `when`",
                    kind.kind
                ));
            }
            let texts = std::iter::once(&kind.title).chain(kind.when.iter().flat_map(|w| {
                std::iter::once(&w.code)
                    .chain(std::iter::once(&w.by))
                    .chain(&w.any)
                    .chain(&w.all)
            }));
            if let Some(long) = texts.into_iter().find(|t| t.len() > RULE_TEXT) {
                return Err(format!(
                    "kind {}: {:?} is longer than {RULE_TEXT} bytes",
                    kind.kind,
                    excerpt(long, 40)
                ));
            }
            if kind.suggests.len() > 4 * RULE_TEXT {
                return Err(format!(
                    "kind {}: `suggests` is at most {} bytes",
                    kind.kind,
                    4 * RULE_TEXT
                ));
            }
        }
        Ok(())
    }

    /// `first`'s rules tried before `then`'s: a plugin's before the app's.
    pub fn then(mut self, then: Rules) -> Rules {
        for note in then.notes {
            if !self.notes.contains(&note) {
                self.notes.push(note);
            }
        }
        if self.subject.is_none() {
            self.subject = then.subject;
        }
        let known: BTreeSet<String> = self.kinds.iter().map(|k| k.kind.clone()).collect();
        self.kinds
            .extend(then.kinds.into_iter().filter(|k| !known.contains(&k.kind)));
        self
    }

    /// The kind that takes `problem`, if any.
    pub fn kind_of(&self, problem: &Problem) -> Option<&Kind> {
        self.kinds
            .iter()
            .find(|kind| kind.when.iter().any(|when| when.holds(problem)))
    }

    pub fn find(&self, kind: &str) -> Option<&Kind> {
        self.kinds.iter().find(|k| k.kind == kind)
    }
}

fn pattern_holds(pattern: &str, text: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => text.starts_with(prefix),
        None => pattern == text,
    }
}

impl When {
    pub fn holds(&self, problem: &Problem) -> bool {
        if self.source != problem.source {
            return false;
        }
        if !self.code.is_empty() && !pattern_holds(&self.code, &problem.code) {
            return false;
        }
        if !self.by.is_empty() && !pattern_holds(&self.by, &problem.by) {
            return false;
        }
        let message = problem.message.to_lowercase();
        let has = |word: &String| message.contains(&word.to_lowercase());
        (self.any.is_empty() || self.any.iter().any(has)) && self.all.iter().all(has)
    }
}

/// One problem, sorted.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fault {
    pub kind: String,
    pub stage: String,
    pub step: u64,
    pub source: Source,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub code: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub decision: String,
    pub message: String,
}

/// One run's faults.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunFaults {
    /// The run's folder below the folder sorted.
    pub run: String,
    pub plugin: String,
    pub harness: String,
    pub model: String,
    pub subject: String,
    pub outcome: String,
    pub ended_by: String,
    pub why: String,
    pub steps: u64,
    /// Whether the case was right, for a bench case.
    pub right: Option<bool>,
    pub faults: Vec<Fault>,
    /// Problems an `ignore` kind took.
    pub ignored: u32,
    /// Problems left out as repeats of one already counted.
    pub repeats: u32,
}

/// The words of a message, for telling a repeat: lower case, digits as
/// `#`, letters, digits and single spaces only.
fn plain_words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut space = true;
    for c in text.chars() {
        let c = if c.is_ascii_digit() {
            '#'
        } else {
            c.to_ascii_lowercase()
        };
        if c.is_alphanumeric() || c == '#' {
            out.push(c);
            space = false;
        } else if !space {
            out.push(' ');
            space = true;
        }
    }
    out.trim_end().to_owned()
}

/// Shortest words a repeat is told by.
const REPEAT_WORDS: usize = 24;
/// Most messages one run remembers for telling repeats.
const REMEMBERED: usize = 4096;

/// Sort the problems of one inspected run. `run` names it among the runs
/// sorted; `truth` is its bench case, when the corpus is at hand.
pub fn sort_run(
    inspection: &Inspection,
    rules: &Rules,
    run: &str,
    truth: Option<&Case>,
) -> RunFaults {
    let summary = &inspection.summary;
    let mut out = RunFaults {
        run: run.to_owned(),
        plugin: inspection.arm.plugin.clone(),
        harness: inspection.arm.harness.clone(),
        model: inspection.arm.model.clone(),
        subject: inspection.subject.clone(),
        outcome: summary.outcome.clone(),
        ended_by: summary.ended_by.clone(),
        why: summary.why.clone(),
        steps: summary.steps,
        right: inspection.case.as_ref().map(|c| c.right),
        ..RunFaults::default()
    };
    // Every problem with the step and stage it was seen at, in order: the
    // step's own, then the notes its model request carried, then the end.
    let mut seen: Vec<(u64, String, Problem)> = Vec::new();
    for step in &inspection.steps {
        for problem in &step.problems {
            seen.push((step.n, step.stage.clone(), problem.clone()));
        }
        if let Some(call) = &step.model {
            for name in &rules.notes {
                if let Some(note) = call.values.get(name).filter(|n| !n.trim().is_empty()) {
                    seen.push((
                        call.asked_at,
                        call.prompt.clone(),
                        Problem {
                            source: Source::Note,
                            code: String::new(),
                            by: name.clone(),
                            decision: String::new(),
                            message: note.clone(),
                        },
                    ));
                }
            }
        }
    }
    if summary.outcome != "made" && !summary.why.is_empty() {
        let last = inspection.steps.last();
        seen.push((
            last.map_or(0, |s| s.n),
            last.map_or_else(|| "start".to_owned(), |s| s.stage.clone()),
            Problem {
                source: Source::End,
                code: if summary.inferred {
                    format!("{}.inferred", summary.ended_by)
                } else {
                    summary.ended_by.clone()
                },
                by: summary.outcome.clone(),
                decision: String::new(),
                message: summary.why.clone(),
            },
        ));
    }
    // Made-up values, against the truth.
    if let Some(case) = truth {
        let stage_of: BTreeMap<&str, (u64, &str)> = inspection
            .steps
            .iter()
            .flat_map(|s| {
                s.recorded
                    .iter()
                    .map(move |r| (r.id.as_str(), (s.n, s.stage.as_str())))
            })
            .collect();
        for decision in &inspection.decisions {
            let Some(expected) = case.expected(&decision.id) else {
                continue;
            };
            if decision.by.is_empty() || decision.by == "person" || holds(&decision.value, expected)
            {
                continue;
            }
            let (code, said) = if decision.passed > 0 {
                ("value.made_up", "while a verifier passed it")
            } else {
                ("value.wrong", "with no verifier passing it")
            };
            let (step, stage) = stage_of
                .get(decision.id.as_str())
                .map_or((0, ""), |(n, s)| (*n, *s));
            seen.push((
                step,
                stage.to_owned(),
                Problem {
                    source: Source::Fact,
                    code: code.into(),
                    by: decision.by.clone(),
                    decision: decision.id.clone(),
                    message: format!(
                        "{} is {} by {}, {said}; the truth is {} ({}).",
                        decision.id,
                        excerpt(&decision.value, 80),
                        decision.by,
                        excerpt(&expected.value, 80),
                        excerpt(&expected.source, 80)
                    ),
                },
            ));
        }
    }
    let mut remembered: Vec<String> = Vec::new();
    for (step, stage, problem) in seen {
        let words = plain_words(&problem.message);
        let derived = matches!(problem.source, Source::Note | Source::End);
        if derived
            && remembered.iter().any(|before| {
                (before.len() >= REPEAT_WORDS && words.contains(before.as_str()))
                    || (words.len() >= REPEAT_WORDS && before.contains(words.as_str()))
            })
        {
            out.repeats += 1;
            continue;
        }
        if !derived && remembered.len() < REMEMBERED && !remembered.contains(&words) {
            remembered.push(words);
        }
        let kind = match rules.kind_of(&problem) {
            Some(kind) if kind.ignore => {
                out.ignored += 1;
                continue;
            }
            Some(kind) => kind.kind.clone(),
            None => format!("unsorted.{}", problem.source.word()),
        };
        out.faults.push(Fault {
            kind,
            stage,
            step,
            source: problem.source,
            code: problem.code,
            by: problem.by,
            decision: problem.decision,
            message: problem.message,
        });
    }
    out
}

/// A kind over all runs.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct KindTotal {
    pub kind: String,
    pub title: String,
    pub suggests: String,
    pub count: u32,
    /// Runs that show it.
    pub runs: u32,
    /// Its count per model.
    pub models: BTreeMap<String, u32>,
}

/// A kind in one model, stage and subject.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub model: String,
    pub stage: String,
    pub subject: String,
    pub kind: String,
    pub count: u32,
    /// The runs that show it (at most 64 named), and how many in all.
    pub runs: Vec<String>,
    pub run_count: u32,
    /// The first message, as an example.
    pub example: String,
}

/// A problem no kind took, by where it was seen and its code.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Unsorted {
    pub source: Source,
    pub code: String,
    pub by: String,
    pub count: u32,
    pub example: String,
}

/// A model's runs: how they ended.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelRuns {
    pub model: String,
    pub runs: u32,
    /// Runs per outcome.
    pub outcomes: BTreeMap<String, u32>,
    pub faults: u32,
}

/// The faults of a folder of runs, sorted and counted.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sorted {
    pub format: u32,
    pub models: Vec<ModelRuns>,
    /// Most first.
    pub kinds: Vec<KindTotal>,
    /// Most first.
    pub groups: Vec<Group>,
    pub unsorted: Vec<Unsorted>,
    pub runs: Vec<RunFaults>,
}

/// Count the sorted runs' faults per kind, and per model, stage, subject
/// and kind.
pub fn sort(runs: Vec<RunFaults>, rules: &Rules) -> Sorted {
    let mut kinds: BTreeMap<String, KindTotal> = BTreeMap::new();
    let mut groups: BTreeMap<(String, String, String, String), Group> = BTreeMap::new();
    let mut unsorted: BTreeMap<(Source, String, String), Unsorted> = BTreeMap::new();
    let mut models: BTreeMap<String, ModelRuns> = BTreeMap::new();
    for run in &runs {
        let model = models
            .entry(run.model.clone())
            .or_insert_with(|| ModelRuns {
                model: run.model.clone(),
                ..ModelRuns::default()
            });
        model.runs += 1;
        *model.outcomes.entry(run.outcome.clone()).or_insert(0) += 1;
        model.faults = model
            .faults
            .saturating_add(u32::try_from(run.faults.len()).unwrap_or(u32::MAX));
        let mut kinds_here = BTreeSet::new();
        for fault in &run.faults {
            let total = kinds.entry(fault.kind.clone()).or_insert_with(|| {
                let known = rules.find(&fault.kind);
                KindTotal {
                    kind: fault.kind.clone(),
                    title: known
                        .map_or_else(|| "Not sorted by any rule".to_owned(), |k| k.title.clone()),
                    suggests: known.map(|k| k.suggests.clone()).unwrap_or_default(),
                    ..KindTotal::default()
                }
            });
            total.count += 1;
            if kinds_here.insert(fault.kind.clone()) {
                total.runs += 1;
            }
            *total.models.entry(run.model.clone()).or_insert(0) += 1;
            let group = groups
                .entry((
                    run.model.clone(),
                    fault.stage.clone(),
                    run.subject.clone(),
                    fault.kind.clone(),
                ))
                .or_insert_with(|| Group {
                    model: run.model.clone(),
                    stage: fault.stage.clone(),
                    subject: run.subject.clone(),
                    kind: fault.kind.clone(),
                    example: excerpt(&fault.message, 300),
                    ..Group::default()
                });
            group.count += 1;
            if !group.runs.contains(&run.run) {
                group.run_count += 1;
                if group.runs.len() < RUNS_NAMED {
                    group.runs.push(run.run.clone());
                }
            }
            if fault.kind.starts_with("unsorted.") {
                let entry = unsorted
                    .entry((fault.source, fault.code.clone(), fault.by.clone()))
                    .or_insert_with(|| Unsorted {
                        source: fault.source,
                        code: fault.code.clone(),
                        by: fault.by.clone(),
                        example: excerpt(&fault.message, 300),
                        ..Unsorted::default()
                    });
                entry.count += 1;
            }
        }
    }
    let mut kinds: Vec<KindTotal> = kinds.into_values().collect();
    kinds.sort_by(|a, b| b.count.cmp(&a.count).then(a.kind.cmp(&b.kind)));
    let mut groups: Vec<Group> = groups.into_values().collect();
    groups.sort_by(|a, b| {
        (
            a.model.as_str(),
            std::cmp::Reverse(a.count),
            a.stage.as_str(),
            a.kind.as_str(),
        )
            .cmp(&(
                b.model.as_str(),
                std::cmp::Reverse(b.count),
                b.stage.as_str(),
                b.kind.as_str(),
            ))
    });
    let mut unsorted: Vec<Unsorted> = unsorted.into_values().collect();
    unsorted.sort_by_key(|u| std::cmp::Reverse(u.count));
    Sorted {
        format: 1,
        models: models.into_values().collect(),
        kinds,
        groups,
        unsorted,
        runs,
    }
}

/// The run folders at or below `root`: each folder that holds a record, a
/// kept run or a bench score, at most [`FIND_DEPTH`] below and at most
/// [`MAX_RUNS`] of them, in path order. Links are not followed.
pub fn find_runs(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((folder, depth)) = stack.pop() {
        if found.len() >= MAX_RUNS {
            break;
        }
        let is_run = [
            super::RECORD_FILE,
            super::RUN_FILE,
            super::bench::SCORE_FILE,
        ]
        .iter()
        .any(|file| folder.join(file).is_file());
        if is_run {
            found.push(folder);
            continue;
        }
        if depth >= FIND_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        let mut below: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.path())
            .collect();
        below.sort();
        for path in below.into_iter().rev() {
            stack.push((path, depth + 1));
        }
    }
    found.sort();
    found
}

/// The run's portable name below `root`, always joining path segments with
/// `/` so reports and JSON match across operating systems.
pub fn run_name(root: &Path, run: &Path) -> String {
    let below = run.strip_prefix(root).unwrap_or(run);
    let segments: Vec<String> = below
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if !segments.is_empty() {
        segments.join("/")
    } else {
        run.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
}

/// The sorted faults as tables: the runs per model, the top kinds per model
/// with what each suggests, the groups, and what no rule took.
pub fn table(sorted: &Sorted, top: usize) -> String {
    use std::fmt::Write;
    let mut s = String::new();
    let _ = writeln!(s, "Runs");
    for model in &sorted.models {
        let outcomes: Vec<String> = model
            .outcomes
            .iter()
            .map(|(o, n)| format!("{n} {o}"))
            .collect();
        let _ = writeln!(
            s,
            "  {:<36} {:>4} runs  {:>6} faults  {}",
            excerpt(&model.model, 36),
            model.runs,
            model.faults,
            outcomes.join(", ")
        );
    }
    let _ = writeln!(s, "\nTop kinds per model");
    for model in &sorted.models {
        let mut mine: Vec<(&KindTotal, u32)> = sorted
            .kinds
            .iter()
            .filter_map(|k| k.models.get(&model.model).map(|n| (k, *n)))
            .collect();
        mine.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.kind.cmp(&b.0.kind)));
        let _ = writeln!(s, "  {}", model.model);
        for (kind, count) in mine.into_iter().take(top) {
            let runs = sorted
                .runs
                .iter()
                .filter(|r| r.model == model.model && r.faults.iter().any(|f| f.kind == kind.kind))
                .count();
            let _ = writeln!(
                s,
                "    {:>6}  {:>3} runs  {:<34} {}",
                count, runs, kind.kind, kind.title
            );
        }
    }
    let _ = writeln!(s, "\nBy model, stage and subject");
    let _ = writeln!(
        s,
        "  {:<28} {:<20} {:<24} {:<32} {:>6} {:>5}",
        "model", "stage", "subject", "kind", "count", "runs"
    );
    for group in &sorted.groups {
        let _ = writeln!(
            s,
            "  {:<28} {:<20} {:<24} {:<32} {:>6} {:>5}",
            excerpt(&group.model, 28),
            excerpt(&group.stage, 20),
            excerpt(&group.subject, 24),
            excerpt(&group.kind, 32),
            group.count,
            group.run_count
        );
    }
    let suggested: Vec<&KindTotal> = sorted
        .kinds
        .iter()
        .filter(|k| !k.suggests.is_empty())
        .collect();
    if !suggested.is_empty() {
        let _ = writeln!(s, "\nWhat each kind suggests");
        for kind in suggested {
            let _ = writeln!(s, "  {} ({}): {}", kind.kind, kind.count, kind.suggests);
        }
    }
    if !sorted.unsorted.is_empty() {
        let _ = writeln!(s, "\nNot sorted by any rule");
        for u in &sorted.unsorted {
            let _ = writeln!(
                s,
                "  {:>6}  {} {} {}: {}",
                u.count,
                u.source.word(),
                u.code,
                u.by,
                excerpt(&u.example, 200)
            );
        }
    }
    s
}
