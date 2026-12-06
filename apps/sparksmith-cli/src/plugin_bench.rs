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
use super::interrupt;
use super::models::{ModelFlags, connect, installed_workflow};
use sparksmith_assist::engine::Bundle;
use sparksmith_assist::engine::bench::{
    Answers, CASE_FILE, Corpus, FolderCache, Measured, corpus_digest, results, run_corpus, table,
    write_results,
};
use sparksmith_assist::workflow;
use sparksmith_automation::cancel::Cancel;
use sparksmith_core::product::SHORT_NAME as CLI;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub const USAGE: &str = "plugin-bench WORKFLOW --corpus DIR --out NEW_DIR [--harness NAME] [--cache DIR]
              [--write-results yes|no] [--answers truth|recommended] [--record FILE] [model flags]
                                   run a plugin on every case of a corpus with a configured model,
                                   score each decision against the case's truth, and print the
                                   harness's results; --write-results yes writes them into the harness;
                                   --answers recommended answers every card as it recommends itself
                                   (never with the truth), so a run goes on headless to its end";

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
    let mut answering = Answers::Truth;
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
            "--answers" => {
                answering = match value.as_str() {
                    "truth" => Answers::Truth,
                    "recommended" => Answers::Recommended,
                    _ => return Err(format!("{flag} is truth or recommended").into()),
                };
            }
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
    let record = model.record.clone();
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
    let (connected, _) = connect(&config, &connection)?;
    // `--record FILE`: every model request and reply also written there,
    // for reading what a model actually sent.
    let mut backend: Box<dyn sparksmith_assist::model::ModelBackend> = match record {
        Some(path) => {
            if path.try_exists()? {
                return Err(format!("{} exists; choose a new file", path.display()).into());
            }
            Box::new(sparksmith_assist::model::record::Recording::new(
                connected, path,
            ))
        }
        None => connected,
    };
    let cancel = interrupt::stop_on_ctrl_c(interrupt::RUN)?;
    let mut fresh = || -> sparksmith_assist::Result<sparksmith_automation::Session> {
        let context =
            super::context().map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        let engine = sparksmith_io::new_project::run_engine(&context)
            .map_err(|why| sparksmith_assist::Error::Config(why.to_string()))?;
        Ok(super::user_session(engine))
    };
    // Every run is a measurement: the bench's runs log theirs in the
    // person's data folder too, beside the app's.
    let log = sparksmith_io::settings::UserDirs::data_from_env()
        .ok()
        .map(|data| data.join(sparksmith_assist::engine::measure::LOG_FILE));
    let scores = Cancel::from(Arc::clone(&cancel)).scope(|| {
        run_corpus(
            &Corpus {
                bundle: &bundle,
                config: &config,
                named: harness.as_deref(),
                grant: config.reach.grant(),
                cases: &folders,
                out: Some(&out),
                log: log.as_deref(),
                answers: answering,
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
            day: &sparksmith_assist::engine::measure::today(),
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
