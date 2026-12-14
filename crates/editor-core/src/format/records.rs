//! The declared field order of every stored record and the sort key of
//! every collection, as data the layout writers use
//! (docs/file-format.md, "Field order" and "Collections").
//!
//! A record's keys are written in this order, identity first: the id (or
//! the key that identifies the record), the record type in a mixed file,
//! then references, names, sizes, geometry and flags. Hashes do not use
//! this order; they use the canonical sorted encoding. The same order is
//! the column order of a table reply. A field the declaration does not
//! list cannot be written, so a new stored field is a change here too.
//!
//! Board-scoped collections and documents store **board-relative** paths
//! (e.g. `"board.json"`, `"circuit/instances.jsonl"`) and are resolved
//! dynamically against a board's directory prefix (`boards/<slug>`) via
//! [`Collection::resolve_path`] / [`DocumentLayout::resolve_path`].

/// How numbers in a file are checked. Stored lengths and angles are integer
/// nanometres and millidegrees; only files that carry dimensionless physical
/// parameters (Dk/Df, SI specs, waiver measurements, extension payloads) allow
/// floats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Numbers {
    IntegersOnly,
    /// Floats are allowed for non-length dimensionless values (e.g. Dk/Df,
    /// SI values, measured waiver numbers, or reverse-DNS extensions).
    FloatsAllowed,
}

/// The keys of one record type, in the order they are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordOrder {
    /// The value of the collection's type field, in a mixed collection.
    pub kind: Option<&'static str>,
    pub fields: &'static [&'static str],
}

/// A layout A file: a header line, then one record per line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collection {
    /// The format name is `sparksmith/<name>`.
    pub name: &'static str,
    /// Relative path in the tree (board-relative for board-scoped collections,
    /// root-relative for `library/*`); `{sheet}` stands for the header's sheet id.
    pub path: &'static str,
    /// Header members after `format` and `version`, in this order.
    pub header: &'static [&'static str],
    /// The field naming each record's type, in a mixed collection.
    pub type_field: Option<&'static str>,
    /// Records are sorted by these fields, in order; each is an integer
    /// or a string, and no two records share the whole key.
    pub sort: &'static [&'static str],
    pub records: &'static [RecordOrder],
    pub numbers: Numbers,
}

impl Collection {
    /// `sparksmith/<name>`, the header's `format`.
    pub fn format(&self) -> String {
        format!("sparksmith/{}", self.name)
    }

    /// The declaration for a record of type `kind` (`None` in a collection
    /// of one type).
    pub fn record(&self, kind: Option<&str>) -> Option<&'static RecordOrder> {
        self.records.iter().find(|r| r.kind == kind)
    }

    /// Whether this collection lives inside a board directory (`boards/<slug>/`).
    pub const fn is_board_scoped(&self) -> bool {
        !starts_with_bytes(self.path, b"library/") && !starts_with_bytes(self.path, b"drafts/")
    }

    /// Full tree path for this collection under `board_prefix` (e.g. `"boards/main"`).
    pub fn resolve_path(&self, board_prefix: &str) -> String {
        if self.is_board_scoped() {
            format!("{board_prefix}/{}", self.path)
        } else {
            self.path.to_owned()
        }
    }
}

/// A layout B file: one object, members one per line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DocumentLayout {
    /// The format name is `sparksmith/<name>`.
    pub name: &'static str,
    /// Relative path in the tree (board-relative for board-scoped documents,
    /// root-relative for root/library/draft manifests and items).
    pub path: &'static str,
    /// Members after `format` and `version`, in this order.
    pub fields: &'static [&'static str],
    /// Array members written one element per line.
    pub tables: &'static [&'static str],
    pub numbers: Numbers,
}

impl DocumentLayout {
    pub fn format(&self) -> String {
        format!("sparksmith/{}", self.name)
    }

    /// Whether this document lives inside a board directory (`boards/<slug>/`).
    pub const fn is_board_scoped(&self) -> bool {
        !starts_with_bytes(self.path, b"library/")
            && !starts_with_bytes(self.path, b"drafts/")
            && !eq_bytes(self.path, b"sparksmith-project.json")
            && !eq_bytes(self.path, b"sparksmith-library.json")
    }

    /// Full tree path for this document under `board_prefix` (e.g. `"boards/main"`).
    pub fn resolve_path(&self, board_prefix: &str) -> String {
        if self.is_board_scoped() {
            format!("{board_prefix}/{}", self.path)
        } else {
            self.path.to_owned()
        }
    }
}

const fn starts_with_bytes(s: &str, prefix: &[u8]) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() < prefix.len() {
        return false;
    }
    let mut i = 0;
    while i < prefix.len() {
        if bytes[i] != prefix[i] {
            return false;
        }
        i += 1;
    }
    true
}

const fn eq_bytes(s: &str, target: &[u8]) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != target.len() {
        return false;
    }
    let mut i = 0;
    while i < target.len() {
        if bytes[i] != target[i] {
            return false;
        }
        i += 1;
    }
    true
}

macro_rules! records {
    ($fields:expr) => {
        &[RecordOrder {
            kind: None,
            fields: $fields,
        }]
    };
}

pub const INSTANCES: Collection = Collection {
    name: "instances",
    path: "circuit/instances.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&[
        "id",
        "component",
        "designator",
        "representation",
        "physical",
        "part",
        "alternates",
        "properties",
        "unused_units",
        "no_connect",
        "functions",
        "pin_config",
        "marking",
        "text_placements",
        "board_only",
        "population",
        "bom_excluded",
        "placement_excluded",
        "ties",
        "companion_of",
    ]),
    numbers: Numbers::IntegersOnly,
};

pub const NETS: Collection = Collection {
    name: "nets",
    path: "circuit/nets.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&["id", "name", "terminals"]),
    numbers: Numbers::IntegersOnly,
};

/// One file per sheet; the sheet's id is in the header and the records do
/// not repeat it.
pub const SHEET: Collection = Collection {
    name: "sheet",
    path: "schematic/sheet-{sheet}.jsonl",
    header: &["sheet"],
    type_field: Some("type"),
    sort: &["type", "id"],
    records: &[
        RecordOrder {
            kind: Some("bus"),
            fields: &["id", "type", "kind", "label", "points"],
        },
        RecordOrder {
            kind: Some("bus_entry"),
            fields: &["id", "type", "bus", "member", "at", "delta"],
        },
        RecordOrder {
            kind: Some("drawing"),
            fields: &["id", "type", "item"],
        },
        RecordOrder {
            kind: Some("junction"),
            fields: &["id", "type", "position", "placed"],
        },
        RecordOrder {
            kind: Some("label"),
            fields: &[
                "id", "type", "name", "kind", "position", "rotation", "manual", "bus",
            ],
        },
        RecordOrder {
            kind: Some("occurrence"),
            fields: &[
                "id", "type", "instance", "unit", "position", "rotation", "mirror",
            ],
        },
        RecordOrder {
            kind: Some("sheet_symbol"),
            fields: &["id", "type", "child", "name", "position", "size", "pins"],
        },
        RecordOrder {
            kind: Some("wire"),
            fields: &["id", "type", "from", "to", "corners"],
        },
    ],
    numbers: Numbers::IntegersOnly,
};

/// Sorted by instance: a placement is identified by the instance it
/// places.
pub const PLACEMENTS: Collection = Collection {
    name: "placements",
    path: "placements.jsonl",
    header: &[],
    type_field: None,
    sort: &["instance"],
    records: records!(&[
        "instance",
        "layer",
        "position",
        "rotation_mdeg",
        "locked",
        "fill_override",
        "pad_fill_overrides",
    ]),
    numbers: Numbers::IntegersOnly,
};

/// Sorted by net, then id: a net's copper is one block of lines.
pub const TRACKS: Collection = Collection {
    name: "tracks",
    path: "tracks.jsonl",
    header: &[],
    type_field: None,
    sort: &["net", "id"],
    records: records!(&[
        "id", "net", "layer", "width_nm", "start", "end", "arc", "teardrop", "locked",
    ]),
    numbers: Numbers::IntegersOnly,
};

/// Sorted by net, then id, as tracks are.
pub const VIAS: Collection = Collection {
    name: "vias",
    path: "vias.jsonl",
    header: &[],
    type_field: None,
    sort: &["net", "id"],
    records: records!(&[
        "id",
        "net",
        "span",
        "drill_nm",
        "diameter_nm",
        "position",
        "tenting",
        "fill",
        "backdrill",
        "locked",
    ]),
    numbers: Numbers::IntegersOnly,
};

/// Fill definitions only: the computed copper is derived data and is not
/// declared, so a fill that still carries it cannot be written (F2 moves
/// it to a cache).
pub const FILLS: Collection = Collection {
    name: "fills",
    path: "fills.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&[
        "id", "net", "layer", "name", "region", "priority", "settings", "outline", "locked",
    ]),
    numbers: Numbers::IntegersOnly,
};

pub const KEEPOUTS: Collection = Collection {
    name: "keepouts",
    path: "keepouts.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&["id", "name", "layers", "forbid", "outline"]),
    numbers: Numbers::IntegersOnly,
};

pub const BLOCKS: Collection = Collection {
    name: "blocks",
    path: "blocks.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&[
        "id",
        "name",
        "locked",
        "members",
        "sheet_region",
        "outline",
        "template",
        "blueprint",
        "slot_bindings",
        "param_values",
    ]),
    numbers: Numbers::FloatsAllowed,
};

/// Sorted by the waiver's key, which identifies it. What it accepted are a
/// check's numbers as measured, of any unit: floats, never rounded.
pub const WAIVERS: Collection = Collection {
    name: "waivers",
    path: "rules/waivers.jsonl",
    header: &[],
    type_field: None,
    sort: &["key"],
    records: records!(&["key", "accepted", "footprints", "given_for", "reason"]),
    numbers: Numbers::FloatsAllowed,
};

/// Per-occurrence physical overrides for repeated schematic sheets.
pub const OCCURRENCE_PARTS: Collection = Collection {
    name: "occurrence_parts",
    path: "circuit/occurrence-parts.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&[
        "id",
        "designator",
        "alternates",
        "marking",
        "text_placements",
        "population",
        "bom_excluded",
        "placement_excluded",
        "ties",
        "companion_of",
    ]),
    numbers: Numbers::IntegersOnly,
};

/// Repeated-sheet bindings (sheet path -> child sheet definition & part map).
pub const SHEET_USES: Collection = Collection {
    name: "sheet_uses",
    path: "schematic/uses.jsonl",
    header: &[],
    type_field: None,
    sort: &["path"],
    records: records!(&["path", "definition", "parts"]),
    numbers: Numbers::IntegersOnly,
};

/// Drawing-local component instances whose original physical occurrence has gone.
pub const SHEET_LOCALS: Collection = Collection {
    name: "sheet_locals",
    path: "schematic/locals.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: INSTANCES.records,
    numbers: Numbers::IntegersOnly,
};

/// Named schematic harness definitions.
pub const HARNESSES: Collection = Collection {
    name: "harnesses",
    path: "schematic/harnesses.jsonl",
    header: &[],
    type_field: None,
    sort: &["name"],
    records: records!(&["name", "members"]),
    numbers: Numbers::IntegersOnly,
};

/// Free silkscreen text on the board.
pub const BOARD_TEXTS: Collection = Collection {
    name: "board_texts",
    path: "board-texts.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&["id", "side", "position", "height_nm", "rotation", "text"]),
    numbers: Numbers::IntegersOnly,
};

/// 3D model traces referenced by part dimensions, stably sorted by their
/// canonical `feature` key so deleting a trace never rewrites later lines.
pub const MODEL_TRACES: Collection = Collection {
    name: "model_traces",
    path: "model-traces.jsonl",
    header: &[],
    type_field: None,
    sort: &["feature"],
    records: records!(&["feature", "package", "design", "status", "geometry", "note"]),
    numbers: Numbers::IntegersOnly,
};

/// Published board interface datums in append-only slot order.
pub const INTERFACE_DATUMS: Collection = Collection {
    name: "interface",
    path: "interface.jsonl",
    header: &[],
    type_field: None,
    sort: &["slot"],
    records: records!(&["slot", "id", "key", "source", "feature", "name"]),
    numbers: Numbers::IntegersOnly,
};

/// Mechanical assembly links (sorted by link id).
pub const ASSEMBLY_LINKS: Collection = Collection {
    name: "assembly_links",
    path: "assembly-links.jsonl",
    header: &[],
    type_field: None,
    sort: &["id"],
    records: records!(&[
        "id",
        "label",
        "assembly_hint",
        "design_hint",
        "component",
        "file_sha256",
        "board_revision",
        "board_sha256",
        "next_ref",
        "references",
        "bindings",
        "consumers",
        "unexported",
        "cycles",
        "agreed",
        "clearance",
    ]),
    numbers: Numbers::IntegersOnly,
};

/// Library revision import/promote origin records.
pub const LIBRARY_ORIGINS: Collection = Collection {
    name: "origins",
    path: "library/origins.jsonl",
    header: &[],
    type_field: None,
    sort: &["local", "origin"],
    records: records!(&["local", "origin", "direction"]),
    numbers: Numbers::IntegersOnly,
};

/// Packed binary asset index (bytes live in `assets/sha256/<hash>`).
pub const LIBRARY_ASSETS: Collection = Collection {
    name: "assets",
    path: "library/assets.jsonl",
    header: &[],
    type_field: None,
    sort: &["hash"],
    records: records!(&["hash", "media_type"]),
    numbers: Numbers::IntegersOnly,
};

/// Generated parts recorded in the project library snapshot.
pub const LIBRARY_GENERATED: Collection = Collection {
    name: "generated",
    path: "library/generated.jsonl",
    header: &[],
    type_field: None,
    sort: &["root"],
    records: records!(&["root", "expansion", "from"]),
    numbers: Numbers::IntegersOnly,
};

/// Import review status carried beside published component revisions.
pub const LIBRARY_REVIEWS: Collection = Collection {
    name: "reviews",
    path: "library/reviews.jsonl",
    header: &[],
    type_field: None,
    sort: &["component"],
    records: records!(&["component", "review"]),
    numbers: Numbers::IntegersOnly,
};

/// Every collection declared so far.
pub const COLLECTIONS: &[Collection] = &[
    INSTANCES,
    NETS,
    SHEET,
    PLACEMENTS,
    TRACKS,
    VIAS,
    FILLS,
    KEEPOUTS,
    BLOCKS,
    WAIVERS,
    OCCURRENCE_PARTS,
    SHEET_USES,
    SHEET_LOCALS,
    HARNESSES,
    BOARD_TEXTS,
    MODEL_TRACES,
    INTERFACE_DATUMS,
    ASSEMBLY_LINKS,
    LIBRARY_ORIGINS,
    LIBRARY_ASSETS,
    LIBRARY_GENERATED,
    LIBRARY_REVIEWS,
];

/// The root project manifest (`sparksmith-project.json`).
pub const PROJECT_MANIFEST: DocumentLayout = DocumentLayout {
    name: "project",
    path: "sparksmith-project.json",
    fields: &[
        "kind",
        "name",
        "project_id",
        "min_reader_version",
        "required_features",
        "material_table",
        "next_definition_id",
        "boards",
        "assemblies",
        "mechanical",
        "extensions",
    ],
    tables: &["boards", "assemblies", "mechanical"],
    numbers: Numbers::FloatsAllowed,
};

/// Per-board title-block properties (`boards/<slug>/properties.json`).
pub const PROPERTIES: DocumentLayout = DocumentLayout {
    name: "properties",
    path: "properties.json",
    fields: &["title", "revision", "date", "author", "company", "custom"],
    tables: &[],
    numbers: Numbers::IntegersOnly,
};

/// Sheets in page order: order is meaning here, so it is a table inside
/// one document, not a sorted collection.
pub const SHEETS: DocumentLayout = DocumentLayout {
    name: "sheets",
    path: "schematic/sheets.json",
    fields: &["sheets", "definitions"],
    tables: &["sheets"],
    numbers: Numbers::IntegersOnly,
};

/// Per-board geometry, stackup, fabrication finish, optional board GUID, and
/// board-local ID counters (`boards/<slug>/board.json`).
pub const BOARD: DocumentLayout = DocumentLayout {
    name: "board",
    path: "board.json",
    fields: &[
        "board_id",
        "size",
        "shape",
        "stackup",
        "fabrication",
        "next",
    ],
    tables: &[],
    numbers: Numbers::FloatsAllowed,
};

/// Part dimensions in user-kept list order (`boards/<slug>/dimensions.json`).
pub const DIMENSIONS: DocumentLayout = DocumentLayout {
    name: "dimensions",
    path: "dimensions.json",
    fields: &["dimensions"],
    tables: &["dimensions"],
    numbers: Numbers::FloatsAllowed,
};

/// Staged floorplan: areas, shared edges, corridors, power rails, intents,
/// rough positions, proposals and decisions (integers only).
pub const FLOORPLAN: DocumentLayout = DocumentLayout {
    name: "floorplan",
    path: "floorplan.json",
    fields: &[
        "layers",
        "power",
        "intents",
        "rough_positions",
        "proposals",
        "decisions",
    ],
    tables: &[
        "layers",
        "power",
        "intents",
        "rough_positions",
        "proposals",
        "decisions",
    ],
    numbers: Numbers::IntegersOnly,
};

/// Board interface slot table metadata (datums live in `boards/<slug>/interface.jsonl`).
pub const INTERFACE_META: DocumentLayout = DocumentLayout {
    name: "interface_meta",
    path: "interface.json",
    fields: &[
        "source_id",
        "next_slot",
        "next_datum",
        "retired",
        "rules_off",
        "published",
    ],
    tables: &[],
    numbers: Numbers::IntegersOnly,
};

/// Manufacturing panelization specification (integers only).
pub const PANEL: DocumentLayout = DocumentLayout {
    name: "panel",
    path: "panel.json",
    fields: &[
        "layout",
        "depanel",
        "rails",
        "tooling_holes",
        "fiducials",
        "hybrid_mouse_bite",
        "hybrid_vscore_horizontal",
        "hybrid_vscore_vertical",
        "boards",
        "rationale",
    ],
    tables: &["tooling_holes", "fiducials", "boards"],
    numbers: Numbers::IntegersOnly,
};

/// Assembly variants in user-kept order.
pub const VARIANTS: DocumentLayout = DocumentLayout {
    name: "variants",
    path: "variants.json",
    fields: &["active", "list"],
    tables: &["list"],
    numbers: Numbers::IntegersOnly,
};

/// Unresolved import review findings (net disagreements and refused tracks).
pub const IMPORT_REVIEW: DocumentLayout = DocumentLayout {
    name: "import_review",
    path: "import-review.json",
    fields: &["net_disagreements", "refused_import_tracks"],
    tables: &["net_disagreements", "refused_import_tracks"],
    numbers: Numbers::IntegersOnly,
};

/// Design rule overrides, net classes, diff pairs, length groups and profiles.
pub const RULES: DocumentLayout = DocumentLayout {
    name: "rules",
    path: "rules/rules.json",
    fields: &[
        "current",
        "source",
        "next_class",
        "next_pair",
        "next_group",
        "overrides",
        "net_classes",
        "assignments",
        "patterns",
        "class_clearances",
        "diff_pairs",
        "length_groups",
        "net_profiles",
    ],
    tables: &[
        "overrides",
        "net_classes",
        "assignments",
        "patterns",
        "class_clearances",
        "diff_pairs",
        "length_groups",
        "net_profiles",
    ],
    numbers: Numbers::FloatsAllowed,
};

/// Embedded fab profile snapshot.
pub const RULE_PROFILE: DocumentLayout = DocumentLayout {
    name: "profile",
    path: "rules/profile.json",
    fields: &[
        "id",
        "name",
        "fabricator",
        "source",
        "drill_files",
        "boards",
        "panel",
        "current_table",
        "drill_rules",
        "charges",
        "options",
        "chosen",
        "rules",
    ],
    tables: &["drill_rules", "charges", "options"],
    numbers: Numbers::FloatsAllowed,
};

/// One immutable published library revision inside `library/<kind>/<id>/r<NNNN>.json`.
pub const LIBRARY_REVISION: DocumentLayout = DocumentLayout {
    name: "revision",
    path: "library/{kind}/{id}/r{rev}.json",
    fields: &["id", "revision", "meta", "definition"],
    tables: &[],
    numbers: Numbers::FloatsAllowed,
};

/// Draft authoring settings and open-draft order.
pub const DRAFTS_SETTINGS: DocumentLayout = DocumentLayout {
    name: "drafts",
    path: "drafts/drafts.json",
    fields: &["grid", "symbols", "order"],
    tables: &[],
    numbers: Numbers::IntegersOnly,
};

/// One unfinished draft definition inside `drafts/<kind>/<id>.json`.
pub const DRAFT_ITEM: DocumentLayout = DocumentLayout {
    name: "draft",
    path: "drafts/{kind}/{id}.json",
    fields: &["id", "base", "meta", "definition"],
    tables: &[],
    numbers: Numbers::FloatsAllowed,
};

/// A library folder's manifest.
pub const LIBRARY_MANIFEST: DocumentLayout = DocumentLayout {
    name: "library",
    path: "sparksmith-library.json",
    fields: &["library", "name", "default_licence"],
    tables: &[],
    numbers: Numbers::IntegersOnly,
};

/// Every document layout declared so far.
pub const DOCUMENTS: &[DocumentLayout] = &[
    PROJECT_MANIFEST,
    PROPERTIES,
    SHEETS,
    BOARD,
    DIMENSIONS,
    FLOORPLAN,
    INTERFACE_META,
    PANEL,
    VARIANTS,
    IMPORT_REVIEW,
    RULES,
    RULE_PROFILE,
    LIBRARY_REVISION,
    DRAFTS_SETTINGS,
    DRAFT_ITEM,
    LIBRARY_MANIFEST,
];
