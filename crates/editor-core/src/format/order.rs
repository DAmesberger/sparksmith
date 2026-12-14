//! The order collections are saved in (docs/file-format.md §1.1, slice F2):
//! every collection whose order means nothing is sorted by its key, so the
//! order in which objects were created or edited never shows in a file and
//! opening then saving changes no byte. Order that means something (sheets
//! in page order, stackup layers, outline segments, the interface's
//! append-only slot table, the part dimensions' list order) is left alone.
//! The audit of every collection is recorded in docs/file-format.md §4.1.
//!
//! [`sort`] runs on write and on read. A collection already in order is not
//! touched, so a shared section stays shared.
use crate::library::Published;
use crate::model::Project;
use crate::model::dimension::ModelTrace;
use crate::model::sheet::SheetUse;
use std::ops::DerefMut;

/// Sort `project`'s collections by their keys (stable, so records that
/// share a key keep their order).
pub fn sort(project: &mut Project) {
    macro_rules! sort {
        (@one $p:ident; $($field:ident).+; _) => {};
        (@one $p:ident; $($field:ident).+; {$f:path}) => { $f(&mut $p.$($field).+) };
        (@one $p:ident; $($field:ident).+; [$key:expr]) => { by_key(&mut $p.$($field).+, $key) };
        ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
            $(sort!(@one project; $($field).+; $order);)*
        };
    }
    // Every collection, from its one declaration (`model::collections`).
    crate::model::collections::collections!(sort);
}

/// Sheet uses by their path.
pub(crate) fn by_path(uses: &mut impl DerefMut<Target = Vec<SheetUse>>) {
    if !uses.is_sorted_by(|a, b| a.path <= b.path) {
        uses.sort_by(|a, b| a.path.cmp(&b.path));
    }
}

/// Model traces sorted stably by their canonical `feature` JSON text (the
/// exact sort key of `records::MODEL_TRACES`).
pub(crate) fn model_traces(traces: &mut impl DerefMut<Target = Vec<ModelTrace>>) {
    let key = |t: &ModelTrace| {
        serde_json::to_value(&t.feature)
            .ok()
            .and_then(|mut v| {
                strip_nulls(&mut v);
                serde_json::to_string(&v).ok()
            })
            .unwrap_or_default()
    };
    by_key(traces, key);
}

fn strip_nulls(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.retain(|_, v| !v.is_null());
            map.values_mut().for_each(strip_nulls);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(strip_nulls),
        _ => {}
    }
}

/// Published revisions by lineage, then revision.
pub(crate) fn revisions<T>(items: &mut impl DerefMut<Target = Vec<Published<T>>>) {
    by_key(items, |p| (p.id, p.revision));
}

/// Reads first, and writes (which copies a shared section) only when the
/// collection is out of order.
fn by_key<T, K: Ord>(items: &mut impl DerefMut<Target = Vec<T>>, key: impl Fn(&T) -> K) {
    if !items.is_sorted_by_key(&key) {
        items.sort_by_key(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Engine;
    use crate::shared::Shared;

    #[test]
    fn sorting_a_sorted_project_shares_every_section() -> crate::Result<()> {
        let project = Engine::showcase()?.project().clone();
        let mut sorted = project.clone();
        sort(&mut sorted);
        assert!(Shared::ptr_eq(&project.tracks, &sorted.tracks));
        assert!(Shared::ptr_eq(&project.placements, &sorted.placements));
        assert!(Shared::ptr_eq(
            &project.library.components,
            &sorted.library.components
        ));
        assert_eq!(project, sorted);
        Ok(())
    }

    #[test]
    fn collections_are_sorted_by_their_keys() -> crate::Result<()> {
        let mut project = Engine::showcase()?.project().clone();
        project.tracks.reverse();
        project.placements.reverse();
        project.library.components.reverse();
        assert!(project.tracks.len() > 1 && project.placements.len() > 1);
        sort(&mut project);
        assert!(project.tracks.is_sorted_by_key(|t| t.id));
        assert!(project.placements.is_sorted_by_key(|p| p.instance));
        assert!(
            project
                .library
                .components
                .is_sorted_by_key(|c| (c.id, c.revision))
        );
        Ok(())
    }
}
