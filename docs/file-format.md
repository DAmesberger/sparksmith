# The Sparksmith file format

This page is the normative contract for Sparksmith's `v0.2` unified project and library files. The reasons, the options that were weighed and the measurements behind them are in the [file-format plan](design/file-format-plan.md). The [founder decisions of 14 November 2026](design/decisions-2026-11-14.md) win over both.

## Status

| Part | State |
|---|---|
| Unified `v0.2` tree (`sparksmith-project.json`, `boards/<slug>/`, `assemblies/`, `mechanical/`, `library/`, `drafts/`, `assets/sha256/`, `cache/`) | Locked (`FILE_VERSION = 1`) in `sparksmith_core::format::{files, layout, records, tree, newer}`. |
| Forward-compat contract (`min_reader_version`, `required_features`, reverse-DNS `extensions`, recursive schema-guided `decode_tree_compat`) | Built in `sparksmith_core::format::{tree, newer}`. |
| Integer-exact physical geometry (`Nm`, `Angle`, `SignedAngle`, `0` remaining `f64` length fields) and uniform `snake_case` enums (`Layer`, `CopperLayer`) | Locked (`xtask f64-lengths` = 0). |
| Fills out of the document, collections sorted by key, order audit ([4.1](#41-order-audit)), schema-vs-`records.rs` completeness gate | Built. |
| ZIP archive and folder store: journaled saves, changed files only, lock, external-change detection, raw-copy preservation of `assemblies/`, `mechanical/`, sibling `boards/*`, `cache/` | Built in `sparksmith_io::persistence::{container, folder}` (auto-detected by `open_project`/`save_project`). |
| Library folders in this layout, canonical revision hashes | F7 |

A `.sparksmith` project is stored either as a folder tree or as a ZIP archive holding that exact same tree (`sparksmith_core::format::tree`, `sparksmith_io::persistence::{container, folder}`). Both forms produce the identical [tree digest](#7-hashes) (excluding disposable `cache/` entries); ZIP archives write entries in sorted path order with fixed `1980-01-01 00:00:00` timestamps for byte-identical re-saves. Legacy `project.json` containers are refused cleanly.

Words: **must** and **never** are rules a reader enforces by refusing the file.

## 1. The project

A project is a unified tree of files. It is stored in one of two forms with the same extension:

- **A folder** named `<name>.sparksmith`, the working form, for git. macOS registers the extension as a package, so Finder shows the folder as one document. On Windows and Linux it is an ordinary folder with a dot in its name.
- **A ZIP** named `<name>.sparksmith` that holds the same tree: "Share as single file", recovery snapshots, bug reports and the browser. Non-board sections (`assemblies/`, `mechanical/`, sibling `boards/<other>/`) and optional `cache/` thumbnails are preserved untouched across re-saves.

A reader tells the two apart when it opens the path: a folder, or a file starting with the ZIP signature. The tree is the same in both forms, so its [digest](#7-hashes) is too.

### 1.1 The tree

```text
<name>.sparksmith/
  sparksmith-project.json        the container manifest (section 5)
  boards/<slug>/                 one directory per board (`[a-z0-9][a-z0-9_-]{0,63}`, default `main`)
    board.json                   optional `board_id` GUID, size, shape, stackup, fabrication, board-local `next` counters
    properties.json              per-board title block (`title`, `revision`, `date`, `author`, `company`, `custom`)
    circuit/
      instances.jsonl            component instances, shared by schematic and board
      nets.jsonl                 net id, name, terminals
      occurrence-parts.jsonl     per-occurrence physical overrides for repeated schematic sheets
    schematic/
      sheets.json                sheets in page order
      sheet-<id>.jsonl           everything drawn on one sheet, named by the sheet's id
      uses.jsonl                 repeated-sheet bindings
      locals.jsonl               drawing-local component instances
      harnesses.jsonl            named schematic harness definitions
    placements.jsonl
    tracks.jsonl                 straight or curved (`arc`) copper tracks
    vias.jsonl
    fills.jsonl                  fill definitions only, never computed copper
    keepouts.jsonl
    blocks.jsonl                 functional blocks
    board-texts.jsonl            free silkscreen text on the board
    dimensions.json              part dimensions in user-kept list order (Layout B)
    model-traces.jsonl           3D model faces and edges referenced by dimensions, stably sorted by `feature`
    floorplan.json               staged floorplan: layers, power rails, intents, rough positions, proposals, decisions
    interface.json               board interface slot table metadata and last publish
    interface.jsonl              published datums in append-only slot order
    assembly-links.jsonl         mechanical assembly links (sampled clearance grids stored in `assets/sha256/<hash>`)
    panel.json                   manufacturing panelization specification (including mixed-board `boards`)
    variants.json                assembly variants in manager order
    import-review.json           unresolved import net disagreements and refused tracks
    rules/
      rules.json                 overrides, net classes, diff pairs, length groups and profiles
      profile.json               the fab profile snapshot
      waivers.jsonl
  assemblies/                    optional multi-board / electro-mechanical assembly manifests (`*.json`)
  mechanical/                    optional mechanical CAD sources (`*.sc`, `*.solidcraft`, `*.step`, `*.glb`, `*.interface.json`)
  library/                       shared project library snapshot across all boards (section 6)
    <kind>/<id>/r<NNNN>.json     immutable published revisions
    origins.jsonl                import/promote origin records
    assets.jsonl                 packed binary asset index
    generated.jsonl              one record per generated part
    reviews.jsonl                import review status
  drafts/
    drafts.json                  draft settings (grids) and open-draft order
    <kind>/<id>.json             unfinished definitions, exactly as written
  assets/sha256/<hash>           content-addressed binary blobs (models, artwork, generator modules, clearance grids)
  cache/                         optional disposable thumbnails (`thumbnail.json`, `thumbnail.png`), excluded from digest
```

- **Names come from ids or validated slugs, never from labels a person can change.** Renaming or reordering a sheet edits one line of `sheets.json` and moves no file. Board directories live at `boards/<slug>/` where `<slug>` matches `[a-z0-9][a-z0-9_-]{0,63}` and is declared in `sparksmith-project.json`'s `boards` table (never hardcoded to `boards/main/`).
- **Order that means something** (sheets, stackup layers, outline segments, part dimensions, assembly variants) is an array inside a Layout B document. Every other collection is sorted by its key (section 4), so creation or editing order never leaks into diffs.
- **Split ID allocators:**
  - `next_definition_id` lives at root in `sparksmith-project.json` so the shared `library/` and `drafts/` directories have a single collision-free lineage allocator across all boards.
  - Board-local `next` counters (`{ id, net, sheet, assembly_link }`) live inside each board's `boards/<slug>/board.json` so edits to independent boards never conflict on the root manifest.
- **Per-board identity & title block:** Root `sparksmith-project.json` holds the container `project_id` GUID. Each board may carry its own optional `board_id` GUID in `boards/<slug>/board.json` (used for Gerber X2 `%TF.ProjectId`, falling back to `project_id` when unset) and owns its own `boards/<slug>/properties.json` (including arbitrary `custom` key/value pairs).
- **Computed fill copper** is never saved. A file holds each fill's definition; whoever opens it refills. Fabrication output refuses an export while a fill is unfilled or stale.
- **Sampled clearance grids** on `assembly-links.jsonl` store their `top_nm`/`bottom_nm` cell arrays as a content-addressed binary blob in `assets/sha256/<hash>` (`cells_asset` with magic header `SSCG\x01\x00\x00\x00`), keeping every JSONL record well under 1 KiB even for 65,536-cell worst-case grids.
- A **folder** may also hold the closed list `.git*`, `.DS_Store`, `.sparksmith-journal.json`, `.sparksmith-stage`, and `.sparksmith.lock`. A reader ignores those and nothing else. Any other file or folder is refused by name, never dropped.

### 1.2 Paths and binary vs. text payloads

Every path in the tree, folders included:

- is lower-case ASCII `[a-z0-9._-]`, names separated by `/`;
- has names of 1 to 64 characters, none starting with a dot;
- is at most 255 characters and 8 levels deep;
- falls into one of the recognized `FileKind` classes checked by `sparksmith_core::format::files::file_kind`:
  - **JSONL collections** (`*.jsonl`, Layout A) and **JSON documents** (`*.json`, Layout B) stored as `FileBytes::Text` (UTF-8 without BOM, Unicode NFC, LF-only);
  - **Content-addressed assets** (`assets/sha256/<64 lower-case hex digits>`) stored as `FileBytes::Asset` (SHA-256 verified against the path);
  - **Mechanical files** (`mechanical/*.sc`, `mechanical/*.solidcraft`, `mechanical/*.step`, `mechanical/*.glb`, `mechanical/*.interface.json`): binary CAD payloads (`.sc`, `.solidcraft`, `.step`, `.glb`) are stored as `FileBytes::Binary` (bypassing text size limits and UTF-8/NFC checks; written with ZIP `Stored` for already-compressed `.sc`/`.solidcraft`/`.glb` and `Deflated` for `.step`);
  - **Disposable caches** (`cache/*.json`, `cache/*.png`): binary `.png` thumbnails are stored as `FileBytes::Binary` (`Stored` in ZIP) and excluded from `FileSet::digest` and folder `DiskIdentity`.

## 2. The two layouts

Both are JSON, written by one encoder from the stored Rust types, so `jq`, Python and the scripts an agent writes read them directly.

### 2.1 Layout A: collections (`.jsonl`)

A collection is a file of many records of one concern.

```json
{"format":"sparksmith/tracks","version":1}
{"id":12,"net":9,"layer":"top","width_nm":300000,"start":[1000000,7355000],"end":[1000000,8600000]}
{"id":394,"net":6,"layer":"top","width_nm":300000,"start":[19750000,7355000],"end":[19750000,8600000]}
```

- **Line 1 is the header**: `format` (`sparksmith/<collection>`), then `version`, then the collection's own header members in declared order (a sheet file adds `"sheet":<id>`).
- **Every further line is one record**, a JSON object with its keys in the record type's [declared order](#4-field-order-and-sort-keys), the id first. A one-object edit is a one-line diff, and `grep '^{"id":394,'` finds an object.
- **Records are sorted** by the collection's sort key. No two records share a whole sort key, and no two share an id.
- A **mixed collection** (one sheet's file) names each record's type in a `type` field, second after the id, and is sorted by type, then id.
- An empty collection is the header alone.

`write_collection` and `read_collection` in `sparksmith_core::format::layout` implement this layout.

### 2.2 Layout B: documents (`.json`)

A document is one object of one concern.

```json
{
  "format":"sparksmith/sheets",
  "version":1,
  "sheets":[
    {"id":1,"name":"Power"},
    {"id":3,"name":"MCU"}
  ]
}
```

- `{` on the first line, `}` on the last.
- One member per line, indented by two spaces: `format`, `version`, then the document's members in declared order. Members are separated by a comma at the end of the line.
- A member the layout marks as a **table** (an array of rows) puts each element on its own line, indented by four spaces, with `]` on a line of its own at two spaces. An empty table is `[]` on the member's line.
- Everything inside a member or a row is written on one line by the value rules below.

`write_document` and `read_document` implement this layout. Library revisions, the manifest, `dimensions.json`, and other single documents use it.

## 3. Value rules

These hold for every value in both layouts.

1. **Text**: UTF-8 without a byte order mark, every string and key in Unicode NFC. Lines end with LF only, the last line included; a CR anywhere is refused (on Windows, check git's `core.autocrlf`; the project's `.gitattributes` sets `* -text`). No empty lines.
2. **Inside a record**: no whitespace; objects nested in a record have their keys sorted by UTF-8 bytes, each key once. Strings are escaped as `serde_json` escapes them.
3. **No `null`.** An absent optional value is left out. A `null` inside an array is refused, since it cannot mean "absent" there.
4. **Defaults are left out** where the type says so (including default-`false` `locked` booleans on tracks, placements, and fills, and empty string fields on `properties.json`). A default is part of the format: changing one is a stored-type change.
5. **Exact integer units & `snake_case` enums:**
   - Lengths are integer nanometres (`Nm`, suffixed `_nm`), points are `[x, y]` integer nanometre pairs (`PointNm`). Zero `f64` length fields exist in stored structs (`xtask f64-lengths` enforces 0).
   - Unsigned angles are integer millidegrees in `0..360_000` (`Angle`, suffixed `_mdeg`). Signed bend/deflection angles are integer millidegrees in `-360_000..=360_000` (`SignedAngle`, suffixed `_mdeg`, e.g. `BendLine.angle_mdeg`).
   - All stored enum variants use `snake_case` — including `Layer` (`"top"`, `"bottom"`) and the unified `CopperLayer` (`"top"`, `{"inner":1}`, `"bottom"`).
   - Only files that carry dimensionless physical/measured values (stackup `Dk`/`Df`, impedance/SI specs, rule waiver measurements, or reverse-DNS `extensions` payloads) permit JSON floats; every pure geometry file refuses them (`Numbers::IntegersOnly`).
6. **Nothing is nested as a string.** A value that is JSON is written as JSON, never as a string holding JSON (e.g. a board or footprint `sketch` is a JSON object with sorted keys, and a waiver `key` is `{"code":…,"objects":[…]}`).
7. **Depth**: at most 64 levels of arrays and objects, as in the canonical codec.

## 4. Field order and sort keys

Each stored record type has one **declared field order**: identity first (the id, or the key that identifies the record), then the record type in a mixed file, then references (net, instance, layer), names, sizes, geometry and flags. It is the key order on disk, the column order of a [table reply](#8-table-replies) and the order in generated documentation. A field the declaration does not list cannot be written, so adding a stored field means declaring it here.

The declarations are data in `sparksmith_core::format::records`, and the encoder uses them. Automated tests verify that every serialized JSON key of every Layout A and Layout B record type is covered by `records.rs` (preventing save-time field omissions). Board-scoped paths below are relative to `boards/<slug>/`.

| File | Record fields, in order | Sorted by | Numbers |
|---|---|---|---|
| `circuit/instances.jsonl` | `id`, `component`, `designator`, `representation`, `physical`, `part`, `alternates`, `properties`, `unused_units`, `no_connect`, `functions`, `pin_config`, `marking`, `text_placements`, `board_only`, `population`, `bom_excluded`, `placement_excluded`, `ties`, `companion_of` | `id` | integers only |
| `circuit/nets.jsonl` | `id`, `name`, `terminals` | `id` | integers only |
| `circuit/occurrence-parts.jsonl` | `id`, `designator`, `alternates`, `marking`, `text_placements`, `population`, `bom_excluded`, `placement_excluded`, `ties`, `companion_of` | `id` | integers only |
| `schematic/sheet-<id>.jsonl` | `bus`: `id`, `type`, `kind`, `label`, `points`<br>`bus_entry`: `id`, `type`, `bus`, `member`, `at`, `delta`<br>`drawing`: `id`, `type`, `item`<br>`junction`: `id`, `type`, `position`, `placed`<br>`label`: `id`, `type`, `name`, `kind`, `position`, `rotation`, `manual`, `bus`<br>`occurrence`: `id`, `type`, `instance`, `unit`, `position`, `rotation`, `mirror`<br>`sheet_symbol`: `id`, `type`, `child`, `name`, `position`, `size`, `pins`<br>`wire`: `id`, `type`, `from`, `to`, `corners` | `type`, then `id` | integers only |
| `schematic/uses.jsonl` | `path`, `definition`, `parts` | `path` | integers only |
| `schematic/locals.jsonl` | same fields as `circuit/instances.jsonl` | `id` | integers only |
| `schematic/harnesses.jsonl` | `name`, `members` | `name` | integers only |
| `placements.jsonl` | `instance`, `layer`, `position`, `rotation_mdeg`, `locked`, `fill_override`, `pad_fill_overrides` | `instance` | integers only |
| `tracks.jsonl` | `id`, `net`, `layer`, `width_nm`, `start`, `end`, `arc`, `teardrop`, `locked` | `net`, then `id` | integers only |
| `vias.jsonl` | `id`, `net`, `span`, `drill_nm`, `diameter_nm`, `position`, `tenting`, `fill`, `backdrill`, `locked` | `net`, then `id` | integers only |
| `fills.jsonl` | `id`, `net`, `layer`, `name`, `region`, `priority`, `settings`, `outline`, `locked` | `id` | integers only |
| `keepouts.jsonl` | `id`, `name`, `layers`, `forbid`, `outline` | `id` | integers only |
| `blocks.jsonl` | `id`, `name`, `locked`, `members`, `sheet_region`, `outline`, `template`, `blueprint`, `slot_bindings`, `param_values` | `id` | floats allowed |
| `board-texts.jsonl` | `id`, `side`, `position`, `height_nm`, `rotation`, `text` | `id` | integers only |
| `model-traces.jsonl` | `feature`, `package`, `design`, `status`, `geometry`, `note` | `feature` | integers only |
| `interface.jsonl` | `slot`, `id`, `key`, `source`, `feature`, `name` | `slot` | integers only |
| `assembly-links.jsonl` | `id`, `label`, `assembly_hint`, `design_hint`, `component`, `file_sha256`, `board_revision`, `board_sha256`, `next_ref`, `references`, `bindings`, `consumers`, `unexported`, `cycles`, `agreed`, `clearance` | `id` | integers only |
| `rules/waivers.jsonl` | `key`, `accepted`, `footprints`, `given_for`, `reason` | `key` | floats allowed |
| `library/origins.jsonl` | `local`, `origin`, `direction` | `local`, `origin` | integers only |
| `library/assets.jsonl` | `hash`, `media_type` | `hash` | integers only |
| `library/generated.jsonl` | `root`, `expansion`, `from` | `root` | integers only |
| `library/reviews.jsonl` | `component`, `review` | `component` | integers only |

| Document | Members after `format` and `version`, in order | Tables | Numbers |
|---|---|---|---|
| `sparksmith-project.json` | `kind`, `name`, `project_id`, `min_reader_version`, `required_features`, `material_table`, `next_definition_id`, `boards`, `assemblies`, `mechanical`, `extensions` | `boards`, `assemblies`, `mechanical` | floats allowed |
| `properties.json` | `title`, `revision`, `date`, `author`, `company`, `custom` | none | integers only |
| `schematic/sheets.json` | `sheets`, `definitions` | `sheets` | integers only |
| `board.json` | `board_id`, `size`, `shape`, `stackup`, `fabrication`, `next` | none | floats allowed |
| `dimensions.json` | `dimensions` | `dimensions` | integers only |
| `floorplan.json` | `layers`, `power`, `intents`, `rough_positions`, `proposals`, `decisions` | all six | integers only |
| `interface.json` | `source_id`, `next_slot`, `next_datum`, `retired`, `rules_off`, `published` | none | integers only |
| `panel.json` | `layout`, `depanel`, `rails`, `tooling_holes`, `fiducials`, `hybrid_mouse_bite`, `hybrid_vscore_horizontal`, `hybrid_vscore_vertical`, `boards`, `rationale` | `tooling_holes`, `fiducials`, `boards` | integers only |
| `variants.json` | `active`, `list` | `list` | integers only |
| `import-review.json` | `net_disagreements`, `refused_import_tracks` | both | integers only |
| `rules/rules.json` | `current`, `source`, `next_class`, `next_pair`, `next_group`, `overrides`, `net_classes`, `assignments`, `patterns`, `class_clearances`, `diff_pairs`, `length_groups`, `net_profiles` | `overrides`..`net_profiles` | floats allowed |
| `rules/profile.json` | `id`, `name`, `fabricator`, `source`, `drill_files`, `boards`, `panel`, `current_table`, `drill_rules`, `charges`, `options`, `chosen`, `rules` | `drill_rules`, `charges`, `options` | floats allowed |
| `library/<kind>/<id>/r<NNNN>.json` | `id`, `revision`, `meta`, `definition` | none | floats allowed |
| `drafts/drafts.json` | `grid`, `symbols`, `order` | none | integers only |
| `drafts/<kind>/<id>.json` | `id`, `base`, `meta`, `definition` | none | floats allowed |
| `sparksmith-library.json` | `library`, `name`, `default_licence` | none | integers only |

Notes:

- **Tracks and vias are sorted by net, then id.** A net's copper is one block of lines: a raw read scoped to a net is one search and one short range, a diff groups changes by net, and two branches that route different nets insert lines in different places and merge cleanly. A line moves only when its net changes. `Track.arc` optionally stores a curved `ArcNm` segment without changing the flat record structure.
- **A sheet file** holds what the records' `sheet` field holds in memory, so its records do not repeat it; the header names the sheet.
- **Computed fill copper is not a stored field**: `Fill::computed` is skipped by serialization, so a fill is written with its definition only.
- **Part dimensions** live in Layout B `boards/<slug>/dimensions.json` (`tables: ["dimensions"]`) so user-chosen list order is stored directly without an auxiliary `dimension_order` vector in `board.json`.
- **Model traces** (`boards/<slug>/model-traces.jsonl`) are stably keyed and sorted by their canonical `feature` JSON key rather than positional index, so removing one trace never rewrites subsequent lines.
- A sort key is made of integers and texts. Integers sort by value, texts by UTF-8 bytes, an integer before a text. A structured key (a waiver's `{"code","objects"}` or a model trace's `feature`) sorts as the canonical JSON text written on the line.

### 4.1 Order audit

Every collection of the project is declared once, with its identities, its saved order and its size section, in `sparksmith_core::model::collections` (`collections!`); the identity check, the drafts' check, `sparksmith_core::format::order::sort` and the save-size sections are generated from it, and a test fails when a field of the project, its sheets or its library is neither declared nor named as not a collection. `sparksmith_core::format::order::sort` sorts the ones whose order means nothing on every write, on every read and after every edit the engine applies, so the document in memory is the document a reopened file gives.

| Collection | Order means | Saved order |
|---|---|---|
| `instances`, `occurrences`, `wires`, `junctions`, `nets`, `tracks`, `vias`, `fills`, `keepouts`, `board_texts`, `blocks`, `labels`, `sheet_symbols`, `sheets.locals`, `drawings`, `assembly_links`, `occurrence_parts` | nothing (creation order) | by `id` |
| `part_dimensions` | the Dimensions list's order, which `layout.dimension_order` sets: document data | left as is in Layout B `boards/<slug>/dimensions.json` |
| `placements` | nothing | by `instance` |
| `model_traces` | nothing (each trace is keyed by its 3D `feature` reference) | by canonical `feature` JSON text |
| library `components`, `symbols`, `packages`, `footprints`, `bindings`, `quantity_kinds`, `fields`, `parts`, `models`, `package_rows` | nothing (publish order) | by lineage, then revision |
| library `origins` | nothing | by `(local, origin)` |
| library `assets` | nothing | by hash |
| library `generated` | nothing | by root revision |
| library `reviews` | nothing | by component lineage |
| `sheets.uses` | nothing | by sheet path |
| `harnesses` | nothing | by harness `name` |
| `production.waivers` | nothing | by key text |
| `interface.datums`, `.retired`, `.rules_off` | slot order | ascending |
| `sheets.list` | page order: annotation, printing, "sheet n of m" | an array in `sheets.json`, left as is |
| `stackup` copper and dielectric layers | top to bottom | arrays in `board.json`, left as is |
| board and fill outline segments, sketch points and curves | the path | arrays in one value, left as is |
| `drafts.items` | the order drafts were opened | `drafts/drafts.json` `order`, one file per draft |
| `net_disagreements`, `refused_import_tracks` | report order | arrays in `import-review.json`, left as is |
| `variants.list` | the order the variant manager lists them in ([assembly variants](assembly-variants.md)) | left as is; each variant's `overrides` is a map by instance id, written in key order |

## 5. The manifest and forward compatibility

`sparksmith-project.json` identifies the container tree and holds what belongs to the whole project:

```json
{
  "format":"sparksmith/project",
  "version":1,
  "kind":"project",
  "name":"ESP32-S31 dev board",
  "project_id":"00000000-0000-4000-8000-000000000001",
  "min_reader_version":1,
  "material_table":1,
  "next_definition_id":42,
  "boards":[
    {"id":"main","name":"ESP32-S31 dev board","path":"boards/main"}
  ]
}
```

- `format` and `version` are the tree's. **Every file in the tree carries the same version.**
- `kind`: `"project"` (default) or `"board"`.
- `min_reader_version` (default `1`): the minimum `FILE_VERSION` required to safely read and edit this file. Any reader with `FILE_VERSION < min_reader_version` **must** hard-refuse the file (`Error::Unsupported`), even in compatibility mode.
- `required_features` (omitted when empty): list of feature capability strings (e.g. `"copper.future_3d"`) a reader **must** understand to safely open, edit, or export this file. Any unknown required feature **must** be hard-refused even in compatibility mode.
- `next_definition_id`: container-wide allocator for shared `library/` and `drafts/` lineage `DefinitionId`s. Board-local object/net/sheet/assembly-link counters live in each board's `boards/<slug>/board.json` (`next`).
- `material_table`: built-in material table revision the library snapshot's package materials are read from.
- `boards`: table of `{ id, name, path }` entries for every board in the container (`path` is validated as `boards/<slug>`).
- `assemblies` (omitted when empty): table of `{ id, name, path }` entries pointing into `assemblies/`.
- `mechanical` (omitted when empty): table of `{ id, path }` entries pointing into `mechanical/`.
- `extensions` (omitted when empty): map of reverse-DNS keys (e.g. `"io.sparksmith.fab.aisler_project_id"`) to arbitrary JSON values for optional tool/vendor metadata that older readers can safely ignore or preserve.

### 5.1 Strict vs. compatibility decoding

- **Strict mode (`decode_tree` / `decode_board_from_tree`)**: refuses unknown files, unknown fields (top-level or nested), unknown record types, `min_reader_version > FILE_VERSION`, non-empty unknown `required_features`, and `version != FILE_VERSION`.
- **Compatibility mode (`decode_tree_compat`)**:
  - Still **hard-refuses** `min_reader_version > FILE_VERSION` or any unknown `required_features`.
  - When a file carries optional newer fields (top-level OR deeply nested inside structs/arrays/maps, whether at `version == FILE_VERSION` or `version > FILE_VERSION`) or unknown newer files, it recursively strips only the unknown fields guided by the compiled JSON schemas (`schemars`), records every stripped `(path, json_pointer, value)` entry and unknown file in `PreservedNewer`, emits user-visible `LoadWarnings`, and marks `DecodedTree::has_preserved_newer() == true` / `PreservedNewer::requires_save_as_or_readonly() == true` so callers never silently overwrite newer data. `merge_preserved_newer` re-injects preserved files and manifest extensions when performing a safe Save-As / re-encode.

## 6. Library folders

A user or team library folder, the project's `library/` snapshot and the shipped parts shelf share one layout. A user or team library folder is a macOS package too, named `<name>.sparklib`; the project's `library/` snapshot inside a project tree has no extension.

```text
<library>/
  sparksmith-library.json            format, version, library id, name, default licence
  components/<lineage>/r0001.json    one immutable file per revision, never rewritten
  symbols/<lineage>/r0001.json
  packages/ footprints/ bindings/ parts/ models/ fields/ quantity-kinds/ package-rows/
  catalog.json                       shelves and tags by lineage; mutable, not revisioned
  generators/<name>/                 a generator bundle: generator.json, the module and its part files
  generated.jsonl                    one record per generated part
  assets/sha256/<hash>
```

- A lineage's kind is a folder: a lineage has one kind, so its path never changes, and a pull request reads "footprints/…/r0003.json added".
- A lineage is a 128-bit id (32 hex digits) in a library folder and the project's small integer in a project snapshot. Import remaps it and records the origin.
- A revision file is layout B with tables per kind: one terminal, pin, pad, graphic or mapping per line.
- Old revisions nothing references stay until an explicit, previewed `library.prune`.
- Part files stay `.solidcraft`, written only by Solidcraft's writer and stored as assets by hash (`ContentHash`).

## 7. Hashes

Hashes never use the file layout. They use the **canonical sorted form**: the encoding of `sparksmith_generator_abi::codec`, with keys sorted by UTF-8 bytes, each once, no whitespace, integers only, absent values left out and strings in NFC. A record's line on disk has its keys in declared order, so it is not its canonical form; the canonical form is computed from the value.

- **Asset**: the SHA-256 of its bytes, which is also its path (`assets/sha256/<hash>`).
- **Revision content hash**: the SHA-256 of the revision's canonical form, independent of Rust field order and of the layout.
- **Generated part result hash**: the SHA-256 of the generation's canonical bytes, as the generator ABI defines it.
- **Tree digest**: the SHA-256 of a listing with one line per non-cache file, in path order (paths compared as bytes): the file's SHA-256 as 64 lower-case hex digits, one space, the path, LF. It is written as 64 lower-case hex digits. The digest is computed, never stored in the tree, because a stored list of hashes would conflict on every merge. `FileSet::digest` computes it. Folder `DiskIdentity` hashes the exact same non-cache file set (including `assemblies/`, `mechanical/`, and sibling `boards/*`).

## 8. Table replies

Agents read the design through scoped queries, not through files. A query that lists records answers with a table: column names once, then one row per record.

```json
{"revision":41,"columns":["id","net","layer","width_nm","start","end","arc","teardrop","locked"],
 "rows":[[4,6,"top",300000,[0,0],[1000000,0],null,null,null]],"more":3}
```

- `revision`: the document revision the rows were read at.
- `columns`: in the record type's declared field order, whatever order a query asks for them in. Without a field list, every declared column at least one row has.
- `rows`: one value per column; `null` where a record leaves the value out. Replies are not files, so `null` is allowed here.
- `more`: how many matching records the reply leaves out after its last row; 0 when it is complete.
- A query over a mixed collection answers one table per record type.

The type is `sparksmith_core::format::table::Table`.

## 9. Bounds

| Limit | Value |
|---|---|
| One line of a collection, with its LF | under 1 MiB |
| One collection file | 64 MiB |
| One document file | 4 MiB |
| One asset or binary mechanical file | 64 MiB |
| One tree, every file once | 512 MiB (the container limit) |
| Files in one tree | 65,536 |

There is no cap on the size of a design beyond these. The limits bound untrusted input, and `FileSet` and both readers enforce them before allocating more.

## 10. Reading

- **Refuse, never guess (strict mode).** A reader accepts exactly the bytes the writer writes for the value it reads, so opening and saving changes no byte. Unknown files, fields, record types and incompatible versions refuse the file; nothing is silently dropped.
- A refusal names the file, the line and what is wrong: `boards/main/tracks.jsonl, line 3: the field "id" comes after "net"; the declared order is id, net, layer, width_nm, start, end, arc, teardrop, locked`.
- A file that a person, script or agent edited into a different but valid spelling (spacing, key order) is refused with its line, and `sparksmith fmt` rewrites it into the canonical on-disk form.
- Every load validates the whole document after reading it.
