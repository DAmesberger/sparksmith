//! Every item layout a shipped bundle carries is one the app can show: each
//! `data/items/*.json` of every workflow under `library/assist/workflows`
//! parses and passes the layout's own checks. A layout that fails is only
//! seen when a run reaches the item, as the KiCad import's end-of-build
//! item was (its table keyed on a column it did not have).
use sparksmith_items::ItemLayout;
use std::path::Path;

type Fallible<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[test]
fn every_shipped_item_layout_is_one_the_app_can_show() -> Fallible {
    let workflows = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../library/assist/workflows");
    let mut checked = 0;
    let mut refused = Vec::new();
    for bundle in std::fs::read_dir(&workflows)? {
        let items = bundle?.path().join("data/items");
        if !items.is_dir() {
            continue;
        }
        for entry in std::fs::read_dir(&items)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let origin = path
                .strip_prefix(&workflows)
                .unwrap_or(&path)
                .display()
                .to_string();
            if let Err(why) = ItemLayout::parse(&std::fs::read_to_string(&path)?, &origin) {
                refused.push(why);
            }
            checked += 1;
        }
    }
    assert!(refused.is_empty(), "{}", refused.join("\n"));
    // Both plugins that show items are read: part design and the KiCad
    // import.
    assert!(
        checked >= 10,
        "only {checked} layouts found under {workflows:?}"
    );
    Ok(())
}
