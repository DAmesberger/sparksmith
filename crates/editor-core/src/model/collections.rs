//! Every collection of a project's records, declared once
//! ([`collections!`]). What used to be kept by hand in three lists (the
//! global identity check, the drafts' check and the saved order) and in
//! the save-size sections is generated from it, so a collection added to
//! the project is in all of them or in none: board texts were missing
//! from the identity check and drafts from five collections (codebase
//! audit 2026-12-03, findings 1 and 6). A test compares the declaration
//! with the project's schema, so a new collection cannot be left out.
//!
//! Each entry is `(path; section; ids; order)`:
//! - `section`: the depth its value is written at in the saved document,
//!   measured on its own by `format::room`; `_` when it is measured with
//!   the rest.
//! - `ids`: `[|record| ids]`, the global identities each record holds;
//!   `{path}`, a function of the whole project giving them; `lineage`,
//!   published revisions whose definition lineages are identities (each
//!   lineage once, whatever its revisions); `_`, none (another allocator,
//!   or none at all).
//! - `order`: `[|record| key]`, saved sorted by that key; `{path}`, sorted
//!   by that function; `_`, its order means something and is kept
//!   (docs/file-format.md §4.1).
use crate::ids::Id;
use crate::model::Project;
use std::collections::BTreeSet;

macro_rules! collections {
    ($mac:ident) => {
        $mac! {
            (instances; 2; [|r| [r.id]]; [|r| r.id]),
            (occurrences; 2; [|r| [r.id]]; [|r| r.id]),
            (wires; 2; [|r| [r.id]]; [|r| r.id]),
            (junctions; 2; [|r| [r.id]]; [|r| r.id]),
            // Nets have their own allocator (`next_net`).
            (nets; 2; _; [|r| r.id]),
            (placements; 2; _; [|r| r.instance]),
            (tracks; 2; [|r| [r.id]]; [|r| r.id]),
            (vias; 2; [|r| [r.id]]; [|r| r.id]),
            // The Dimensions list's order, set by `layout.dimension_order`.
            (part_dimensions; 2; [|r| [r.id]]; _),
            // Sorted stably by canonical feature key so deleting trace #0
            // does not rewrite subsequent lines in model-traces.jsonl.
            (model_traces; 2; _; {crate::format::order::model_traces}),
            (fills; 2; [|r| [r.id]]; [|r| r.id]),
            (keepouts; 2; [|r| [r.id]]; [|r| r.id]),
            (board_texts; 2; [|r| [r.id]]; [|r| r.id]),
            (blocks; 2; [|r| [r.id]]; [|r| r.id]),
            (labels; 2; [|r| [r.id]]; [|r| r.id]),
            (sheet_symbols; 2;
                [|r| std::iter::once(r.id).chain(r.pins.iter().map(|pin| pin.id))];
                [|r| r.id]),
            (sheets.uses; 3; _; {crate::format::order::by_path}),
            (sheets.locals; 3; [|r| [r.id]]; [|r| r.id]),
            (drawings; 2; [|r| [r.id]]; [|r| r.id]),
            (buses; 2; [|r| [r.id.0]]; [|r| r.id]),
            (bus_entries; 2; [|r| [r.id.0]]; [|r| r.id]),
            (harnesses; 2; _; [|r| r.name.to_lowercase()]),
            // The interface's slot table is append-only; validation keeps
            // its order.
            (interface; 2; _; _),
            // Linked mechanical assemblies (own allocator `next_assembly_link`).
            (assembly_links; 2; _; [|r| r.id]),
            // The variant manager's order.
            (variants; _; {crate::instances::variants::ids}; _),
            // Floorplan: corners, edges, areas, corridors, proposals and decisions.
            (floorplan; 2; {crate::model::floorplan::ids}; {crate::model::floorplan::sort}),
            (library.components; 3; lineage; {crate::format::order::revisions}),
            (library.symbols; 3; lineage; {crate::format::order::revisions}),
            (library.packages; 3; lineage; {crate::format::order::revisions}),
            (library.footprints; 3; lineage; {crate::format::order::revisions}),
            (library.bindings; 3; lineage; {crate::format::order::revisions}),
            (library.quantity_kinds; 3; lineage; {crate::format::order::revisions}),
            (library.fields; 3; lineage; {crate::format::order::revisions}),
            (library.parts; 3; lineage; {crate::format::order::revisions}),
            (library.models; 3; lineage; {crate::format::order::revisions}),
            (library.package_rows; 3; lineage; {crate::format::order::revisions}),
            (library.origins; 3; _; [|r| (r.local, r.origin)]),
            // Measured without their bytes, by `format::room`.
            (library.assets; _; _; [|r| r.hash]),
            (library.generated; 3; _; [|r| r.root]),
            (library.reviews; 3; _; [|r| r.component]),
        }
    };
}
pub(crate) use collections;

macro_rules! object_ids {
    (@one $p:ident; $($field:ident).+; _) => { std::iter::empty::<Id>() };
    (@one $p:ident; $($field:ident).+; lineage) => { std::iter::empty::<Id>() };
    (@one $p:ident; $($field:ident).+; {$f:path}) => { $f($p) };
    (@one $p:ident; $($field:ident).+; [$f:expr]) => { $p.$($field).+.iter().flat_map($f) };
    ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
        /// The identities the project's objects hold, from every
        /// collection: what a draft's lineage may not be.
        pub fn object_ids(p: &Project) -> impl Iterator<Item = Id> + '_ {
            std::iter::empty::<Id>()
                $(.chain(object_ids!(@one p; $($field).+; $ids)))*
        }
    };
}
collections!(object_ids);

macro_rules! lineages {
    (@one $p:ident; $set:ident; $($field:ident).+; lineage) => {
        $set.extend($p.$($field).+.iter().map(|r| r.id.0));
    };
    (@one $p:ident; $set:ident; $($field:ident).+; $other:tt) => {};
    ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
        /// The library's definition lineages, each once.
        pub fn lineages(p: &Project) -> BTreeSet<Id> {
            let mut set = BTreeSet::new();
            $(lineages!(@one p; set; $($field).+; $ids);)*
            set
        }
    };
}
collections!(lineages);

/// Every identity the project allocates: its lineages, then its objects'.
/// Each is nonzero, below `next_id` and held once (`validate`).
pub fn global_ids(p: &Project) -> impl Iterator<Item = Id> + '_ {
    lineages(p).into_iter().chain(object_ids(p))
}

macro_rules! declared {
    ($(($($field:ident).+; $section:tt; $ids:tt; $order:tt)),* $(,)?) => {
        /// Every declared collection's path, as `a.b`.
        #[cfg(test)]
        pub(crate) const DECLARED: &[&str] = &[$(stringify!($($field).+)),*];
    };
}
collections!(declared);

#[cfg(test)]
mod tests {
    use super::*;

    /// The serialized fields of `T`, from its schema.
    fn fields<T: schemars::JsonSchema>() -> BTreeSet<String> {
        let schema = schemars::schema_for!(T);
        schema
            .get("properties")
            .and_then(|p| p.as_object())
            .map(|p| p.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn declared(prefix: &str) -> BTreeSet<String> {
        DECLARED
            .iter()
            .map(|path| path.replace(' ', ""))
            .filter_map(|path| match prefix {
                "" => Some(path.split('.').next().unwrap_or_default().to_owned()),
                _ => path.strip_prefix(&format!("{prefix}.")).map(str::to_owned),
            })
            .collect()
    }

    /// Every field of the project, its sheets and its library is a
    /// declared collection or named here as not one, with why: a new
    /// collection that is in neither fails this test, so it cannot be left
    /// out of the identity check, the drafts' check, the saved order and
    /// the size sections (codebase audit 2026-12-03, finding 6).
    #[test]
    fn every_collection_of_the_project_is_declared() {
        let cases: [(&str, BTreeSet<String>, &[&str]); 3] = [
            (
                "",
                fields::<Project>(),
                &[
                    // Values, not collections of records.
                    "name",
                    "next_id",
                    "next_definition_id",
                    "next_net",
                    "board_size",
                    "stackup",
                    "fabrication",
                    "material_table",
                    "rules",
                    "board_shape",
                    "properties",
                    "production",
                    "next_assembly_link",
                    // Reports of an import, checked on their own
                    // (`model::import_review`), holding no identities.
                    "net_disagreements",
                    "refused_import_tracks",
                    // Holders of declared collections.
                    "sheets",
                    "library",
                ],
            ),
            (
                "sheets",
                fields::<crate::model::sheet::Sheets>(),
                // Page order and the sheet allocator; definitions are
                // sheet ids, a set.
                &["list", "next", "definitions"],
            ),
            ("library", fields::<crate::library::Library>(), &[]),
        ];
        for (prefix, all, not_collections) in cases {
            let declared = declared(prefix);
            let named: BTreeSet<String> = not_collections.iter().map(|s| (*s).to_owned()).collect();
            let missing: Vec<_> = all
                .iter()
                .filter(|f| !declared.contains(*f) && !named.contains(*f))
                .collect();
            assert!(
                missing.is_empty(),
                "{prefix:?}: declare in collections! or name as not a collection: {missing:?}"
            );
            let unknown: Vec<_> = declared
                .union(&named)
                .filter(|f| !all.contains(*f))
                .collect();
            assert!(unknown.is_empty(), "{prefix:?}: no such field: {unknown:?}");
        }
    }

    /// The generated identities are the ones the project holds: every
    /// object of the showcase, including its board texts, fills, keepouts,
    /// blocks, dimensions and variants, which the hand lists missed.
    #[test]
    fn the_generated_ids_include_every_collection() -> crate::Result<()> {
        let project = crate::Engine::showcase()?.project().clone();
        let ids: BTreeSet<Id> = object_ids(&project).collect();
        let held = project
            .fills
            .iter()
            .map(|r| r.id)
            .chain(project.keepouts.iter().map(|r| r.id))
            .chain(project.board_texts.iter().map(|r| r.id))
            .chain(project.blocks.iter().map(|r| r.id))
            .chain(project.part_dimensions.iter().map(|r| r.id))
            .chain(crate::instances::variants::ids(&project));
        for id in held {
            assert!(ids.contains(&id), "{id}");
        }
        assert_eq!(
            lineages(&project),
            project.library.revisions().iter().map(|r| r.id.0).collect()
        );
        Ok(())
    }
}
