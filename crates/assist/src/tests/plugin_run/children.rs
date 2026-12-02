//! Child runs (`sub`, slice K2): a run starts another plugin as a child
//! under its own grant held to the child's reach, on the same model and
//! person, kept beside it; the child's ledger comes back under a handle,
//! and a child starts no child of its own.
use super::*;
use crate::engine::CHILDREN_FOLDER;

/// The fixture with a note layout to show and the inputs a parent run
/// takes: `child`, `grandchild`, `show` and `show_data`.
fn family(dir: &Path) -> Fallible<Bundle> {
    plugin(dir, |manifest| {
        for (name, max) in [
            ("child", 64),
            ("grandchild", 64),
            ("show", 64),
            ("show_data", 4096),
        ] {
            manifest["inputs"][name] =
                json!({"type": "text", "title": name, "optional": true, "max": max});
        }
    })?;
    let items = dir.join("data/items");
    std::fs::create_dir_all(&items)?;
    std::fs::write(
        items.join("note.json"),
        json!({"format": 1, "name": "note", "title_at": "/title",
            "parts": [{"part": "text", "at": "/text"}],
            "actions": [{"id": "continue", "title": "Continue", "primary": true}]})
        .to_string(),
    )?;
    Ok(Bundle::load(load::load_folder(dir, Source::User)?, None)?)
}

/// A person who continues every item shown and keeps each item's id.
#[derive(Default)]
struct Reader {
    items: Vec<u32>,
    open: Vec<u32>,
}

impl Person for Reader {
    fn show(&mut self, shown: &Shown<'_>) {
        if let Shown::Item { id, .. } = shown {
            self.items.push(*id);
            self.open.push(*id);
        }
    }

    fn close(&mut self, _id: u32) {}

    fn wait(&mut self, open: &[(u32, Open)]) -> Waited {
        match self.open.pop() {
            Some(id) if open.iter().any(|(waits, _)| *waits == id) => Waited::Did {
                id,
                action: "continue".into(),
                values: json!({}),
            },
            _ => Waited::Gone,
        }
    }
}

/// A parent run of the fixture that starts `child` (with `grandchild`
/// as the child's own child), the children it may start being `children`.
fn parent_run(
    bundle: &Bundle,
    children: &[Bundle],
    child: &str,
    grandchild: &str,
    keep: &Path,
    reader: &mut Reader,
) -> Fallible<PluginOutcome> {
    let dir = tempfile::tempdir()?;
    let mut inputs = given(&dir, "")?;
    inputs.insert("child".into(), json!(child));
    inputs.insert("grandchild".into(), json!(grandchild));
    inputs.insert("show".into(), json!("note"));
    inputs.insert(
        "show_data".into(),
        json!(json!({"title": "From the child", "text": "Read me"}).to_string()),
    );
    let config = local_config(131_072)?;
    let mut backend = openai(Vec::new(), &config);
    let mut session = profiled_session();
    Ok(run_plugin(
        PluginRun {
            bundle,
            inputs,
            grant: caller(&config),
            config: &config,
            named: None,
            via: String::new(),
            window: true,
            keep: Some(keep),
            cache: None,
            log: None,
            children,
        },
        &mut backend,
        &mut session,
        reader,
        &AtomicBool::new(false),
    )?)
}

fn ended(outcome: &PluginOutcome) -> Fallible<(Outcome, Value)> {
    match &outcome.end {
        End::Ended(ended) => Ok((ended.outcome, serde_json::from_str(&ended.result)?)),
        other => Err(format!("{other:?}").into()),
    }
}

#[test]
fn a_child_runs_on_the_same_person_under_its_own_ids_and_hands_back_its_ledger() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle = family(&dir.path().join("step-fixture"))?;
    let keep = tempfile::tempdir()?;
    let mut reader = Reader::default();
    let outcome = parent_run(
        &bundle,
        std::slice::from_ref(&bundle),
        "step-fixture",
        "",
        keep.path(),
        &mut reader,
    )?;
    let (outcome, result) = ended(&outcome)?;
    // The child showed its item to the parent's person, under an id of
    // its own, and ended with the answer; the parent ended as it did.
    assert_eq!(reader.items, [(1 << 20) + 1], "{result}");
    assert_eq!(outcome, Outcome::Made, "{result}");
    assert_eq!(result["child"]["action"], "continue", "{result}");
    assert!(
        result["ledger"]
            .as_str()
            .is_some_and(|handle| handle.starts_with("blob:")),
        "{result}"
    );
    // Kept beside the parent, with its own record.
    let child = keep.path().join(CHILDREN_FOLDER).join("1");
    let kept = std::fs::read_to_string(child.join(RUN_FILE))?;
    assert!(kept.contains("child of step-fixture"), "{kept}");
    let record = std::fs::read_to_string(child.join(RECORD_FILE))?;
    // Its documents were the parent's, given by title: the child's start
    // names the parent's datasheet, never a path.
    assert!(record.contains(r#"\"title\":\"exr22.pdf\""#), "{record}");
    assert!(!record.contains(&dir.path().to_string_lossy().to_string()));
    Ok(())
}

#[test]
fn a_child_starts_no_child_and_a_plugin_not_given_is_not_started() -> Fallible {
    let dir = tempfile::tempdir()?;
    let bundle = family(&dir.path().join("step-fixture"))?;
    let keep = tempfile::tempdir()?;
    // The child would start a grandchild: it is refused, so the child
    // ends failed, and so does its parent, saying why.
    let outcome = parent_run(
        &bundle,
        std::slice::from_ref(&bundle),
        "step-fixture",
        "step-fixture",
        keep.path(),
        &mut Reader::default(),
    )?;
    let (outcome, result) = ended(&outcome)?;
    assert_eq!(outcome, Outcome::Failed, "{result}");
    assert!(
        result["child"]["child"]["error"]
            .as_str()
            .is_some_and(|why| why.contains("may not start step-fixture")),
        "{result}"
    );
    // A run given no children starts none.
    let outcome = parent_run(
        &bundle,
        &[],
        "step-fixture",
        "",
        keep.path(),
        &mut Reader::default(),
    )?;
    let (outcome, result) = ended(&outcome)?;
    assert_eq!(outcome, Outcome::Failed, "{result}");
    assert!(
        result["child"]["error"]
            .as_str()
            .is_some_and(|why| why.contains("may not start step-fixture")),
        "{result}"
    );
    Ok(())
}
