//! `run-inspect` and `run-faults`: a plugin run's folder read into one
//! timeline, and the problems of a folder of runs sorted into kinds
//! (`docs/decision-engine.md`, "Inspecting a run" and "Sorting failures").
//! Both read only what the runs left; nothing is called, nothing is sent.
use super::Result;
use sparksmith_assist::engine::bench::Case;
use sparksmith_assist::engine::faults::{self, RULES_FILE, Rules};
use sparksmith_assist::engine::inspect::{self, Inspection, Options};
use sparksmith_core::product::SHORT_NAME as CLI;
use sparksmith_io::shipped::{Shelf, ShippedLibrary};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const USAGE: &str = "run-inspect RUN_DIR [--step N] [--json]
                                   one plugin run (an app run's folder or a bench case's) as a
                                   timeline: per step the stage, the event, the requests, the model
                                   request with its tokens and conversation, every refusal and
                                   verifier result, the cards and answers; a summary of how it ended
                                   and where the attempts went. --step N shows that step's whole
                                   text with the content of the handles it names
  run-faults DIR... [--corpus DIR] [--rules FILE]... [--top N] [--json]
                                   every run under the folders, its problems sorted into kinds by
                                   the rules in faults.json (the app's, the plugin's, then --rules
                                   first) and counted per model, stage and subject; --corpus reads
                                   each bench case's truth to find values made up";

/// The app's generic rules, when the shipped library is found.
fn app_rules() -> Option<Rules> {
    let shipped = ShippedLibrary::locate().ok()?;
    Rules::read(&shipped.shelf(Shelf::Assist).join(RULES_FILE)).ok()
}

/// A plugin's own rules (`data/faults.json` in its bundle), when it is
/// installed and has them.
fn plugin_rules(id: &str) -> Option<Rules> {
    if id.is_empty() {
        return None;
    }
    let listed = sparksmith_assist::workflow::load::host();
    let found = listed.iter().find(|l| l.id == id)?;
    let folder = found.loaded.as_ref()?.folder.join("data").join(RULES_FILE);
    folder
        .is_file()
        .then(|| Rules::read(&folder).ok())
        .flatten()
}

/// The rules for runs of `plugin`: `given` first, then the plugin's, then
/// the app's.
fn rules_for(plugin: &str, given: &Rules, cache: &mut BTreeMap<String, Rules>) -> Rules {
    cache
        .entry(plugin.to_owned())
        .or_insert_with(|| {
            let mut rules = given.clone();
            if let Some(own) = plugin_rules(plugin) {
                rules = rules.then(own);
            }
            if let Some(app) = app_rules() {
                rules = rules.then(app);
            }
            rules
        })
        .clone()
}

fn number(flag: &str, value: &str) -> Result<u64> {
    value
        .parse()
        .map_err(|_| format!("{flag} takes a whole number, not {value:?}").into())
}

/// `run-inspect RUN_DIR [--step N] [--json]`.
pub fn inspect(args: &[String]) -> Result<()> {
    let usage = || format!("usage: {CLI} {USAGE}");
    let mut folder: Option<PathBuf> = None;
    let mut options = Options::default();
    let mut json = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--step" => {
                let value = it
                    .next()
                    .ok_or_else(|| format!("--step needs a value\n{}", usage()))?;
                options.step = Some(number("--step", value)?);
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n{}", usage()).into());
            }
            path if folder.is_none() => folder = Some(PathBuf::from(path)),
            _ => return Err(usage().into()),
        }
    }
    let folder = folder.ok_or_else(usage)?;
    if !folder.is_dir() {
        return Err(format!("{} is not a folder", folder.display()).into());
    }
    // A first look for the plugin, whose rules may name the subject input.
    let first = inspect::inspect(&folder, &Options::default());
    let mut cache = BTreeMap::new();
    let rules = rules_for(&first.arm.plugin, &Rules::default(), &mut cache);
    options.subject_input = rules.subject.clone();
    let inspection = if options.subject_input.is_some() || options.step.is_some() {
        inspect::inspect(&folder, &options)
    } else {
        first
    };
    if json {
        super::print(&serde_json::to_value(&inspection)?)
    } else {
        print!("{}", inspect::text(&inspection));
        Ok(())
    }
}

/// The run's name below the folder it was found in.
fn run_name(root: &Path, run: &Path) -> String {
    let below = run.strip_prefix(root).unwrap_or(run);
    let name = below.to_string_lossy().into_owned();
    if name.is_empty() {
        run.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        name
    }
}

/// `run-faults DIR... [--corpus DIR] [--rules FILE]... [--top N] [--json]`.
pub fn faults(args: &[String]) -> Result<()> {
    let usage = || format!("usage: {CLI} {USAGE}");
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut corpus: Option<PathBuf> = None;
    let mut given = Rules {
        format: 1,
        ..Rules::default()
    };
    let mut json = false;
    let mut top = 6usize;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let mut value = |flag: &str| {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))
        };
        match arg.as_str() {
            "--json" => json = true,
            "--corpus" => corpus = Some(PathBuf::from(value("--corpus")?)),
            "--rules" => {
                let path = PathBuf::from(value("--rules")?);
                given = given.then(Rules::read(&path)?);
            }
            "--top" => {
                top = usize::try_from(number("--top", &value("--top")?)?).unwrap_or(usize::MAX);
            }
            flag if flag.starts_with("--") => {
                return Err(format!("unknown option {flag}\n{}", usage()).into());
            }
            path => roots.push(PathBuf::from(path)),
        }
    }
    if roots.is_empty() {
        return Err(usage().into());
    }
    let mut cache = BTreeMap::new();
    let mut runs = Vec::new();
    let mut all_rules = given.clone();
    for root in &roots {
        let found = faults::find_runs(root);
        if found.is_empty() {
            return Err(format!("{} holds no run folder", root.display()).into());
        }
        for folder in found {
            let first: Inspection = inspect::inspect(&folder, &Options::default());
            let rules = rules_for(&first.arm.plugin, &given, &mut cache);
            let inspection = match &rules.subject {
                Some(input) => inspect::inspect(
                    &folder,
                    &Options {
                        step: None,
                        subject_input: Some(input.clone()),
                    },
                ),
                None => first,
            };
            let case = match (&corpus, &inspection.case) {
                (Some(corpus), Some(facts)) if !facts.case.is_empty() => {
                    Case::load(&corpus.join(&facts.case), &[]).ok()
                }
                _ => None,
            };
            let name = if roots.len() > 1 {
                format!(
                    "{}/{}",
                    root.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default(),
                    run_name(root, &folder)
                )
            } else {
                run_name(root, &folder)
            };
            runs.push(faults::sort_run(&inspection, &rules, &name, case.as_ref()));
            all_rules = all_rules.then(rules);
        }
    }
    let sorted = faults::sort(runs, &all_rules);
    if json {
        super::print(&serde_json::to_value(&sorted)?)
    } else {
        print!("{}", faults::table(&sorted, top));
        Ok(())
    }
}
