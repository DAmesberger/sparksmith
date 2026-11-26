//! `plugin-bench`: measure a plugin's harness on a corpus with a
//! configured model (`docs/decision-engine.md`, "The bench").
//!
//! Each case of the corpus runs on a project of its own; a decision that
//! reaches the person is answered with the case's truth. The scores are
//! printed as a table (held cases as a total only) and as the harness's
//! results; with `--write-results yes` the results are written into the
//! harness, which then counts as tuned for the model until one of its
//! files changes. Model answers are kept by request in `--cache` (in the
//! output folder when it is not given), so a run after a change asks the
//! model only what changed. Nothing is uploaded.
use super::Result;
use super::design_part::{ModelFlags, connect, installed_workflow};
use super::interrupt;
use sparksmith_assist::engine::Bundle;
use sparksmith_assist::engine::bench::{
    CASE_FILE, Corpus, FolderCache, Measured, corpus_digest, results, run_corpus, table,
    write_results,
};
use sparksmith_assist::workflow;
use sparksmith_automation::cancel::Cancel;
use sparksmith_core::product::SHORT_NAME as CLI;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const USAGE: &str = "plugin-bench WORKFLOW --corpus DIR --out NEW_DIR [--harness NAME] [--cache DIR]
              [--write-results yes|no] [the model options of design-part]
                                   run a plugin on every case of a corpus with a configured model,
                                   score each decision against the case's truth, and print the
                                   harness's results; --write-results yes writes them into the harness";

/// The day as `YYYY-MM-DD` (UTC), from days since 1970-01-01.
fn day(days: u64) -> String {
    // Civil date from a day count (the proleptic Gregorian calendar).
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + u64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

fn today() -> String {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    day(seconds / 86_400)
}

/// The cases of `corpus`: its folders that hold a case file, by name.
fn cases(corpus: &Path) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(corpus)
        .map_err(|e| format!("{}: {e}", corpus.display()))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.join(CASE_FILE).is_file())
        .collect();
    found.sort();
    if found.is_empty() {
        return Err(format!(
            "{} holds no case: a case is a folder with {CASE_FILE}",
            corpus.display()
        )
        .into());
    }
    Ok(found)
}

pub fn run(args: &[String]) -> Result<()> {
    let usage = || format!("usage: {CLI} {USAGE}");
    let Some((id, rest)) = args.split_first() else {
        return Err(usage().into());
    };
    let (mut corpus, mut out, mut cache) = (PathBuf::new(), PathBuf::new(), None);
    let (mut harness, mut write) = (None, false);
    let mut model = ModelFlags::default();
    let mut it = rest.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value\n{}", usage()))?
            .clone();
        match flag.as_str() {
            "--corpus" => corpus = PathBuf::from(value),
            "--out" => out = PathBuf::from(value),
            "--cache" => cache = Some(PathBuf::from(value)),
            "--harness" => harness = Some(value),
            "--write-results" => {
                write = match value.as_str() {
                    "yes" => true,
                    "no" => false,
                    _ => return Err(format!("{flag} is yes or no").into()),
                };
            }
            other => {
                if !model.take(other, value)? {
                    return Err(format!("unknown option {other}\n{}", usage()).into());
                }
            }
        }
    }
    if corpus.as_os_str().is_empty() || out.as_os_str().is_empty() {
        return Err(usage().into());
    }
    if out.try_exists()? {
        return Err(format!("{} exists; choose a new output folder", out.display()).into());
    }
    let (config, connection) = model.configure()?;
    let loaded = installed_workflow(id)?;
    // The person's own harnesses for this plugin, when they have any.
    let own = sparksmith_io::settings::UserDirs::from_env()
        .ok()
        .map(|dirs| {
            workflow::load::user_folder(&dirs.config)
                .join(id)
                .join(workflow::plugin::HARNESSES_FOLDER)
        })
        .filter(|folder| folder.is_dir());
    let bundle = Bundle::load(loaded, own.as_deref())?;
    let chosen = bundle.choose(&config.profile.model, harness.as_deref())?;
    let folders = cases(&corpus)?;
    std::fs::create_dir_all(&out)?;
    let mut answers = FolderCache::new(&cache.unwrap_or_else(|| out.join("answers")))?;
    let (mut backend, _) = connect(&config, &connection)?;
    let cancel = interrupt::stop_on_ctrl_c(interrupt::RUN)?;
    let mut fresh = || -> sparksmith_assist::Result<sparksmith_automation::Session> {
        let context =
            super::context().map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        let engine = sparksmith_io::new_project::run_engine(&context)
            .map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        Ok(super::user_session(engine))
    };
    let scores = Cancel::from(Arc::clone(&cancel)).scope(|| {
        run_corpus(
            &Corpus {
                bundle: &bundle,
                config: &config,
                named: harness.as_deref(),
                grant: config.reach.grant(),
                cases: &folders,
                out: Some(&out),
            },
            backend.as_mut(),
            &mut fresh,
            Some(&mut answers),
            &cancel,
        )
    })?;
    eprint!("{}", table(&scores));
    eprintln!(
        "model requests: {} asked, {} answered from the cache",
        answers.misses, answers.hits
    );
    if chosen.warns() {
        eprintln!(
            "the plugin has no harness for {}: it ran on {}",
            config.profile.model, chosen.harness.file.name
        );
    }
    let name = corpus
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("corpus");
    let digest = corpus_digest(name, &folders)?;
    let measured = results(
        &bundle,
        chosen.harness,
        &Measured {
            model: &config.profile.model,
            context_tokens: config.profile.capabilities.context_tokens,
            vision: config.profile.capabilities.vision,
            corpus: &digest,
            day: &today(),
        },
        &scores,
    );
    super::print(&serde_json::to_value(&measured)?)?;
    if write {
        let folder = match (&own, chosen.harness.own) {
            (Some(own), true) => own.join(&chosen.harness.file.name),
            _ => bundle
                .loaded
                .folder
                .join(workflow::plugin::HARNESSES_FOLDER)
                .join(&chosen.harness.file.name),
        };
        write_results(&folder, &measured)?;
        eprintln!(
            "results: {}",
            folder.join(workflow::plugin::RESULTS_FILE).display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_day_count_is_its_civil_date() {
        assert_eq!(day(0), "1970-01-01");
        assert_eq!(day(59), "1970-03-01");
        assert_eq!(day(11_016), "2000-02-29");
        assert_eq!(day(20_783), "2026-11-26");
    }
}
