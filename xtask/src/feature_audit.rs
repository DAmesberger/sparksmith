//! `cargo xtask feature-audit [--generate | --check [--strict]]`:
//! Mechanical 6-registry codebase walker that extracts every user-facing UI
//! command, workspace/panel, core operation/query & automation verb family,
//! shipped parametric 3D generator, verification (`FindingCode`) domain,
//! offline guide topic, and website media shot slug into ONE CI-enforced
//! `docs/feature-matrix.toml`.
//!
//! `--check` fails if ANY UI command, panel, shipped generator, `FindingCode`
//! domain, or automation verb family is orphaned (not mapped to a `[[feature]]`
//! in `docs/feature-matrix.toml`), or if any referenced guide or media shot
//! does not exist. Passing `--strict` also fails on `TODO:` guide/shot gaps.
use crate::{Result, record_website, root};
use serde::{Deserialize, Serialize};
use sparksmith_core::diagnostics::FindingCode;
use sparksmith_io::shipped::ShippedLibrary;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use syn::visit::Visit;

/// Relative path from repo root to the single source of truth matrix.
const MATRIX_REL: &str = "docs/feature-matrix.toml";

/// Walked snapshot of all 6 authoritative registries in the repository.
#[derive(Debug, Default)]
pub(crate) struct WalkedRegistries {
    /// 1. Every UI `Command` ID across `commands.rs` and editor key tables.
    pub ui_commands: BTreeSet<String>,
    /// 2. Workspaces, PCB dialogs, and docked help panels.
    pub workspaces: BTreeSet<String>,
    pub dialogs: BTreeSet<String>,
    pub panels: BTreeSet<String>,
    /// 3. Core `Operation`/`Query` enum variants and automation verbs.
    pub core_operations: BTreeSet<String>,
    pub core_queries: BTreeSet<String>,
    pub automation_verbs: BTreeSet<String>,
    pub automation_families: BTreeSet<String>,
    /// 4. Shipped parametric 3D generator bundles in `library/generators/*`.
    pub generators: BTreeSet<String>,
    /// 5. Verification domains (`FindingCode::ALL` dotted prefixes).
    pub finding_domains: BTreeSet<String>,
    pub finding_code_count: usize,
    /// 6. Existing offline guides (`guides/<stem>`) and `record_website` shots.
    pub guides: BTreeSet<String>,
    pub media_shots: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MatrixFile {
    pub meta: MatrixMeta,
    #[serde(rename = "feature")]
    pub features: Vec<FeatureRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct MatrixMeta {
    pub schema_version: u32,
    pub walked_ui_commands: usize,
    pub walked_panels: usize,
    pub walked_core_operations: usize,
    pub walked_core_queries: usize,
    pub walked_automation_verbs: usize,
    pub walked_generators: usize,
    pub walked_finding_domains: usize,
    pub walked_guides: usize,
    pub walked_media_shots: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct FeatureRow {
    pub id: String,
    pub title: String,
    pub workspace: String,
    pub unique_differentiator: bool,
    #[serde(default)]
    pub commands: Vec<String>,
    #[serde(default)]
    pub panels: Vec<String>,
    #[serde(default)]
    pub generators: Vec<String>,
    #[serde(default)]
    pub finding_domains: Vec<String>,
    #[serde(default)]
    pub automation_families: Vec<String>,
    pub guide_topic: String,
    pub help_context_id: String,
    pub media_shot: String,
    pub qa_shard: String,
    pub qa_status: String,
    pub youtube_chapter: String,
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    match args {
        [flag] if flag == "--generate" => generate(&root()?),
        [flag] if flag == "--check" => check_with(&root()?, false),
        [a, b] if (a == "--check" && b == "--strict") || (a == "--strict" && b == "--check") => {
            check_with(&root()?, true)
        }
        [] => check_with(&root()?, false),
        _ => Err("usage: cargo xtask feature-audit [--generate | --check [--strict]]".into()),
    }
}

pub(crate) fn check() -> Result<()> {
    check_with(&root()?, false)
}

/// Walk all 6 authoritative registries in `repo_root`.
pub(crate) fn walk_registries(repo_root: &Path) -> Result<WalkedRegistries> {
    let mut reg = WalkedRegistries::default();

    // Registry 1: UI Commands (`apps/sparksmith/src/commands.rs` + editor key tables).
    collect_ui_commands(repo_root, &mut reg)?;

    // Registry 2: Workspaces, dialogs, and docked panels (`library/help/topics/panels/*.md`).
    collect_workspaces_and_panels(repo_root, &mut reg)?;

    // Registry 3: Core `Operation`/`Query` & automation verbs.
    collect_core_and_automation(repo_root, &mut reg)?;

    // Registry 4: Shipped `Generator` bundles (`library/generators/*`).
    let shipped = ShippedLibrary::at(&repo_root.join("library"))?;
    for name in shipped.generators()? {
        reg.generators.insert(name);
    }

    // Registry 5: Every `FindingCode` verification domain.
    reg.finding_code_count = FindingCode::ALL.len();
    for code in FindingCode::ALL {
        if let Some((domain, _)) = code.as_str().split_once('.') {
            reg.finding_domains.insert(domain.to_owned());
        }
    }

    // Registry 6: Existing guides (`library/help/topics/guides/*.md`) & `record_website` shots.
    let guides_dir = repo_root.join("library/help/topics/guides");
    if guides_dir.is_dir() {
        for entry in std::fs::read_dir(&guides_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                reg.guides.insert(format!("guides/{stem}"));
            }
        }
    }
    for shot in record_website::manifest() {
        reg.media_shots.insert(shot.slug.to_owned());
    }

    Ok(reg)
}

fn first_str_lit(expr: &syn::Expr) -> Option<String> {
    if let syn::Expr::Lit(syn::ExprLit {
        lit: syn::Lit::Str(s),
        ..
    }) = expr
    {
        Some(s.value())
    } else {
        None
    }
}

fn is_command_id(s: &str) -> bool {
    let Some((prefix, rest)) = s.split_once('.') else {
        return false;
    };
    !prefix.is_empty()
        && !rest.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-' | b'_')
        })
        && !s.ends_with(".rs")
        && !s.ends_with(".md")
}

struct CommandsVisitor {
    ids: BTreeSet<String>,
    layer_suffixes: BTreeSet<String>,
    in_defaults: bool,
}

impl<'ast> Visit<'ast> for CommandsVisitor {
    fn visit_item_fn(&mut self, node: &'ast syn::ItemFn) {
        let prev = self.in_defaults;
        if node.sig.ident == "defaults" {
            self.in_defaults = true;
        }
        syn::visit::visit_item_fn(self, node);
        self.in_defaults = prev;
    }

    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let Some(first) = node.args.first().and_then(first_str_lit) {
            let fn_name = match &*node.func {
                syn::Expr::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
                _ => None,
            };
            match fn_name.as_deref() {
                Some("new") if is_command_id(&first) => {
                    // Command::new("id", ...) or KeyDecl::new("id", ...)
                    self.ids.insert(first);
                }
                Some("app" | "tool" | "tab" | "key" | "dialog" | "arrange" | "view")
                    if self.in_defaults && is_command_id(&first) =>
                {
                    self.ids.insert(first);
                }
                _ => {}
            }
        }
        syn::visit::visit_expr_call(self, node);
    }

    fn visit_expr_macro(&mut self, node: &'ast syn::ExprMacro) {
        if self.in_defaults
            && node.mac.path.is_ident("vec")
            && let Ok(exprs) = node.mac.parse_body_with(
                syn::punctuated::Punctuated::<syn::Expr, syn::Token![,]>::parse_terminated,
            )
        {
            for expr in &exprs {
                self.visit_expr(expr);
            }
        }
        syn::visit::visit_expr_macro(self, node);
    }

    fn visit_expr_tuple(&mut self, node: &'ast syn::ExprTuple) {
        if self.in_defaults
            && node.elems.len() == 4
            && let Some(first) = node.elems.first().and_then(first_str_lit)
        {
            if first.starts_with("view.") && is_command_id(&first) {
                self.ids.insert(first);
            } else if matches!(
                first.as_str(),
                "vias"
                    | "silk-top"
                    | "silk-bottom"
                    | "courtyard"
                    | "assembly"
                    | "holes"
                    | "components"
            ) {
                self.layer_suffixes.insert(format!("pcb.layer.{first}"));
            }
        }
        syn::visit::visit_expr_tuple(self, node);
    }
}

struct KeyDeclVisitor {
    ids: BTreeSet<String>,
}

impl<'ast> Visit<'ast> for KeyDeclVisitor {
    fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
        if let syn::Expr::Path(p) = &*node.func
            && p.path.segments.last().is_some_and(|s| s.ident == "new")
            && p.path.segments.iter().any(|s| s.ident == "KeyDecl")
            && let Some(id) = node.args.first().and_then(first_str_lit)
            && is_command_id(&id)
        {
            self.ids.insert(id);
        }
        syn::visit::visit_expr_call(self, node);
    }
}

fn collect_ui_commands(repo_root: &Path, reg: &mut WalkedRegistries) -> Result<()> {
    let cmd_path = repo_root.join("apps/sparksmith/src/commands.rs");
    let cmd_src = std::fs::read_to_string(&cmd_path)?;
    let cmd_ast = syn::parse_file(&cmd_src)
        .map_err(|e| format!("{}: syn parse failed: {e}", cmd_path.display()))?;
    let mut visitor = CommandsVisitor {
        ids: BTreeSet::new(),
        layer_suffixes: BTreeSet::new(),
        in_defaults: false,
    };
    visitor.visit_file(&cmd_ast);
    reg.ui_commands.extend(visitor.ids);
    reg.ui_commands.extend(visitor.layer_suffixes);
    // Dynamic per-copper-layer toggles generated by `pcb.layer.copper-{n}`.
    if cmd_src.contains("pcb.layer.copper-{n}") {
        reg.ui_commands.insert("pcb.layer.copper-*".to_owned());
    }

    // Editor key tables registered in `Registry::standard()`.
    for rel in [
        "apps/sparksmith/src/schematic_editor/wire_tool.rs",
        "apps/sparksmith/src/pcb_editor/route_tool.rs",
        "apps/sparksmith/src/pcb_editor/tune_tool.rs",
        "apps/sparksmith/src/pcb_editor/commands.rs",
        "apps/sparksmith/src/kit/list/keys.rs",
    ] {
        let p = repo_root.join(rel);
        let src = std::fs::read_to_string(&p)?;
        let ast =
            syn::parse_file(&src).map_err(|e| format!("{}: syn parse failed: {e}", p.display()))?;
        let mut kv = KeyDeclVisitor {
            ids: BTreeSet::new(),
        };
        kv.visit_file(&ast);
        reg.ui_commands.extend(kv.ids);
    }
    Ok(())
}

fn collect_enum_variants(path: &Path, enum_name: &str) -> Result<BTreeSet<String>> {
    let src = std::fs::read_to_string(path)?;
    let ast =
        syn::parse_file(&src).map_err(|e| format!("{}: syn parse failed: {e}", path.display()))?;
    let mut out = BTreeSet::new();
    for item in ast.items {
        if let syn::Item::Enum(en) = item
            && en.ident == enum_name
        {
            for v in en.variants {
                out.insert(v.ident.to_string());
            }
        }
    }
    Ok(out)
}

fn collect_workspaces_and_panels(repo_root: &Path, reg: &mut WalkedRegistries) -> Result<()> {
    reg.workspaces =
        collect_enum_variants(&repo_root.join("apps/sparksmith/src/shell.rs"), "Workspace")?;
    reg.dialogs = collect_enum_variants(
        &repo_root.join("apps/sparksmith/src/commands.rs"),
        "PcbDialog",
    )?;

    let panels_dir = repo_root.join("library/help/topics/panels");
    if panels_dir.is_dir() {
        for entry in std::fs::read_dir(&panels_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("md")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                reg.panels.insert(stem.to_owned());
            }
        }
    }
    Ok(())
}

fn collect_core_and_automation(repo_root: &Path, reg: &mut WalkedRegistries) -> Result<()> {
    let core_lib = repo_root.join("crates/editor-core/src/lib.rs");
    reg.core_operations = collect_enum_variants(&core_lib, "Operation")?;
    reg.core_queries = collect_enum_variants(&core_lib, "Query")?;

    // Extract automation verbs from `crates/automation/src/session.rs` (`#[serde(rename = "family.verb")]`).
    let session_src = std::fs::read_to_string(repo_root.join("crates/automation/src/session.rs"))?;
    let mut rest = session_src.as_str();
    let needle = "serde(rename = \"";
    while let Some(idx) = rest.find(needle) {
        rest = &rest[idx + needle.len()..];
        if let Some(end) = rest.find('"') {
            let verb = &rest[..end];
            if let Some((family, action)) = verb.split_once('.')
                && !family.is_empty()
                && !action.is_empty()
                && !action.contains('.')
                && verb.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_')
                })
            {
                reg.automation_verbs.insert(verb.to_owned());
                reg.automation_families.insert(family.to_owned());
            }
            rest = &rest[end + 1..];
        }
    }
    Ok(())
}

/// Static definition of a user-facing feature group before attaching walked registry items.
struct FeatureSpec {
    id: &'static str,
    title: &'static str,
    workspace: &'static str,
    unique_differentiator: bool,
    guide_topic: &'static str,
    help_context_id: &'static str,
    media_shot: &'static str,
    qa_shard: &'static str,
    youtube_chapter: &'static str,
}

const FEATURE_SPECS: &[FeatureSpec] = &[
    // ── Shard 1: Welcome, Global, Schematic, Buses, Pin-Mux, Rhai Pin Rules, ERC ──
    FeatureSpec {
        id: "welcome-and-project-files",
        title: "Welcome, Project Files, Git Folders & Crash Recovery",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/save-recover",
        help_context_id: "panel/files",
        media_shot: "TODO:welcome-project-files",
        qa_shard: "shard-1",
        youtube_chapter: "ch8-hub-coop-ai",
    },
    FeatureSpec {
        id: "workspaces-and-navigation",
        title: "Workspaces, Project Browser, Canvas Navigation & Lists",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/moving-around",
        help_context_id: "panel/browser",
        media_shot: "view-2d",
        qa_shard: "shard-1",
        youtube_chapter: "ch1-cold-open",
    },
    FeatureSpec {
        id: "command-palette-and-shortcuts",
        title: "Command Palette & Rebindable Keyboard Shortcuts",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/keyboard",
        help_context_id: "panel/palette",
        media_shot: "TODO:command-palette",
        qa_shard: "shard-1",
        youtube_chapter: "",
    },
    FeatureSpec {
        id: "undo-redo-and-clipboard",
        title: "Atomic Undo/Redo & Multi-Object Clipboard",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/undo",
        help_context_id: "panel/ribbon",
        media_shot: "TODO:undo-clipboard",
        qa_shard: "shard-1",
        youtube_chapter: "",
    },
    FeatureSpec {
        id: "schematic-capture-and-wiring",
        title: "Schematic Capture, Wiring, Labels & Sheet Drawing",
        workspace: "schematic",
        unique_differentiator: false,
        guide_topic: "guides/wiring",
        help_context_id: "panel/schematic",
        media_shot: "TODO:schematic-capture",
        qa_shard: "shard-1",
        youtube_chapter: "ch2-schematic-pinmux",
    },
    FeatureSpec {
        id: "schematic-buses-and-harnesses",
        title: "Buses, Harnesses & Multi-Sheet Hierarchy",
        workspace: "schematic",
        unique_differentiator: true,
        guide_topic: "guides/sheets",
        help_context_id: "guides/sheets",
        media_shot: "schematic-buses",
        qa_shard: "shard-1",
        youtube_chapter: "ch2-schematic-pinmux",
    },
    FeatureSpec {
        id: "schematic-annotation-and-erc",
        title: "Designator Annotation, Net Ties & Live ERC",
        workspace: "schematic",
        unique_differentiator: false,
        guide_topic: "guides/issues",
        help_context_id: "guides/issues",
        media_shot: "TODO:schematic-erc",
        qa_shard: "shard-1",
        youtube_chapter: "ch2-schematic-pinmux",
    },
    FeatureSpec {
        id: "schematic-pdf-printing",
        title: "Vector Schematic PDF Printing & Title Blocks",
        workspace: "schematic",
        unique_differentiator: false,
        guide_topic: "guides/schematic-pdf",
        help_context_id: "guides/schematic-pdf",
        media_shot: "TODO:schematic-pdf",
        qa_shard: "shard-1",
        youtube_chapter: "",
    },
    FeatureSpec {
        id: "pin-mux-and-rhai-rules",
        title: "CubeMX-Style Pin-Mux Solver & Rhai Pin Rules",
        workspace: "schematic",
        unique_differentiator: true,
        guide_topic: "TODO:guides/pin-mux",
        help_context_id: "panel/pin-mux",
        media_shot: "TODO:pin-mux-solver",
        qa_shard: "shard-1",
        youtube_chapter: "ch2-schematic-pinmux",
    },
    FeatureSpec {
        id: "issues-panel-and-waivers",
        title: "Live Issues Panel, Fix Cards & Audited Waivers",
        workspace: "global",
        unique_differentiator: true,
        guide_topic: "guides/waivers",
        help_context_id: "panel/issues",
        media_shot: "TODO:issues-waivers",
        qa_shard: "shard-1",
        youtube_chapter: "ch5-routing-autorouter",
    },
    // ── Shard 2: Part Editor, Parametric WASM Generators, 3D Markings, check-bodies ──
    FeatureSpec {
        id: "part-editor-symbol-and-properties",
        title: "Component Editor: Symbol Drawing, Fields & Part Resolution",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "guides/own-part",
        help_context_id: "panel/component",
        media_shot: "datasheet-to-part",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "part-editor-footprint-and-sketch",
        title: "Component Editor: Parametric Footprint Sketch & Pad Layout",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "guides/parameters",
        help_context_id: "guides/parameters",
        media_shot: "TODO:footprint-sketch",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "part-editor-pinout-and-mapping",
        title: "Component Editor: Pinout Tables, Terminal Binding & Peripherals",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "TODO:guides/pinout-editor",
        help_context_id: "panel/component",
        media_shot: "datasheet-to-part",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "generators-ic-and-discrete",
        title: "Sandboxed WASM Generators: ICs, Passives & Power Packages",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "TODO:guides/generators-ic",
        help_context_id: "panel/component",
        media_shot: "TODO:generators-ic-showcase",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "generators-connectors-and-hardware",
        title: "Sandboxed WASM Generators: Connectors, Switches & Board Hardware",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "TODO:guides/generators-connectors",
        help_context_id: "panel/component",
        media_shot: "TODO:generators-connectors-showcase",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "marking-3d-and-body-checks",
        title: "Photorealistic 3D Top/Cylindrical Markings, QR/SVG & check-bodies",
        workspace: "component",
        unique_differentiator: true,
        guide_topic: "TODO:guides/markings-3d",
        help_context_id: "panel/model-3d",
        media_shot: "visual-3d-review",
        qa_shard: "shard-2",
        youtube_chapter: "ch6-parts-generators-markings",
    },
    FeatureSpec {
        id: "library-sources-and-catalog",
        title: "Local Library Sources, Catalog Search & Versioned Updates",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/libraries",
        help_context_id: "panel/libraries",
        media_shot: "TODO:library-sources",
        qa_shard: "shard-2",
        youtube_chapter: "ch8-hub-coop-ai",
    },
    // ── Shard 3: Smart Parametric Blueprints, Floorplan, Parametric Board Shape ──
    FeatureSpec {
        id: "update-pcb-and-placement",
        title: "Update PCB from Schematic, Placement & Parts/Vias Table",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/update-pcb",
        help_context_id: "panel/layout",
        media_shot: "gpu-placement",
        qa_shard: "shard-3",
        youtube_chapter: "ch4-board-sketch-floorplan",
    },
    FeatureSpec {
        id: "pcb-arrange-and-alignment",
        title: "Align, Distribute & Precision Board Arrangement",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/arrange",
        help_context_id: "guides/arrange",
        media_shot: "TODO:pcb-arrange",
        qa_shard: "shard-3",
        youtube_chapter: "",
    },
    FeatureSpec {
        id: "layout-blocks-and-blueprints",
        title: "Smart Parametric Blueprints & Reusable Layout Blocks",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/blocks",
        help_context_id: "guides/blocks",
        media_shot: "TODO:smart-blueprints",
        qa_shard: "shard-3",
        youtube_chapter: "ch3-blueprints-rhai",
    },
    FeatureSpec {
        id: "floorplan-zones-and-corridors",
        title: "Live Floorplan Zones, Corridors & Color Modes",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "TODO:guides/floorplan",
        help_context_id: "panel/layout",
        media_shot: "floorplan-live",
        qa_shard: "shard-3",
        youtube_chapter: "ch4-board-sketch-floorplan",
    },
    FeatureSpec {
        id: "parametric-board-shape-sketch",
        title: "Parametric SolidCraft Board Shape Sketch & Cutouts",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/board-shape",
        help_context_id: "guides/board-shape",
        media_shot: "parametric-pcb",
        qa_shard: "shard-3",
        youtube_chapter: "ch4-board-sketch-floorplan",
    },
    FeatureSpec {
        id: "board-dimensions-and-3d-parts",
        title: "Live Parametric 2D/3D Dimensions & 3D Mechanical Parts",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/dimensions",
        help_context_id: "guides/dimensions",
        media_shot: "dimension-3d",
        qa_shard: "shard-3",
        youtube_chapter: "ch4-board-sketch-floorplan",
    },
    // ── Shard 4: Routing, Length Tuning, Fills, Autorouter, DRC, 3D, Peel, PDN, Variants ──
    FeatureSpec {
        id: "manual-routing-and-shove",
        title: "Manual 45° Push-and-Shove Routing & Track Widths",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/routing",
        help_context_id: "guides/routing",
        media_shot: "sparkroute-shove",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "vias-and-fanout",
        title: "Via Placement, Via Types & Automatic SMD/BGA Fanout",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/via-types",
        help_context_id: "guides/via-types",
        media_shot: "ten-k-vias-3d",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "high-speed-pairs-and-tuning",
        title: "Differential Pairs, Controlled Impedance & Length Tuning",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/pairs",
        help_context_id: "guides/pairs",
        media_shot: "TODO:diff-pair-tuning",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "autorouter-and-stuck-route",
        title: "Strict DRC-Clean Autorouter & Stuck-Route Diagnostics",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "TODO:guides/autorouter",
        help_context_id: "panel/layout",
        media_shot: "guided-build",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "copper-fills-and-keepouts",
        title: "Copper Fills/Pours, Thermal Reliefs & Keepout Zones",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/fills",
        help_context_id: "guides/fills",
        media_shot: "TODO:copper-fills",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "board-silkscreen-and-text",
        title: "Board Silkscreen, Legend & TrueType Board Text",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/board-text",
        help_context_id: "guides/board-text",
        media_shot: "TODO:board-text",
        qa_shard: "shard-4",
        youtube_chapter: "",
    },
    FeatureSpec {
        id: "pcb-layer-view-and-focus",
        title: "Copper Layer Switching, Layer Focus & Net Highlighting",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/layer-view",
        help_context_id: "guides/layer-view",
        media_shot: "view-2d",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "design-rules-and-net-classes",
        title: "Design Rules, Fab Profiles, Stackups & Net Classes",
        workspace: "pcb",
        unique_differentiator: false,
        guide_topic: "guides/stackups",
        help_context_id: "guides/fab-profiles",
        media_shot: "TODO:rules-and-stackup",
        qa_shard: "shard-4",
        youtube_chapter: "ch5-routing-autorouter",
    },
    FeatureSpec {
        id: "pcb-3d-viewport-and-peel",
        title: "Photorealistic 3D Viewport, Layer Peel & Follow-Net X-Ray",
        workspace: "pcb-3d",
        unique_differentiator: true,
        guide_topic: "guides/view-3d",
        help_context_id: "panel/model-3d",
        media_shot: "view-peel",
        qa_shard: "shard-4",
        youtube_chapter: "ch1-cold-open",
    },
    FeatureSpec {
        id: "pdn-3d-heatmap",
        title: "Live 3D Power Distribution Network (PDN) IR-Drop Heatmap",
        workspace: "pcb-3d",
        unique_differentiator: true,
        guide_topic: "TODO:guides/pdn-heatmap",
        help_context_id: "panel/model-3d",
        media_shot: "TODO:pdn-heatmap-3d",
        qa_shard: "shard-4",
        youtube_chapter: "ch1-cold-open",
    },
    FeatureSpec {
        id: "assembly-variants-and-bom",
        title: "Assembly Variants (DNP/Substitutes) & Supply-Chain BOM",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/variants",
        help_context_id: "guides/variants",
        media_shot: "TODO:assembly-variants",
        qa_shard: "shard-4",
        youtube_chapter: "ch7-manufacturing-variants",
    },
    // ── Shard 5: Production, SolidCraft Export, Firmware, KiCad, Hub, AI/MCP, Settings ──
    FeatureSpec {
        id: "production-odb-and-gerbers",
        title: "Production Files: ODB++ v8.1, Gerbers, Drill & Fab PDFs",
        workspace: "pcb",
        unique_differentiator: true,
        guide_topic: "guides/fab-output",
        help_context_id: "guides/fab-output",
        media_shot: "production-odb",
        qa_shard: "shard-5",
        youtube_chapter: "ch7-manufacturing-variants",
    },
    FeatureSpec {
        id: "solidcraft-3d-export-and-assembly",
        title: "Native Parametric SolidCraft 3D Export & Linked Assemblies",
        workspace: "pcb-3d",
        unique_differentiator: true,
        guide_topic: "guides/export-disabled",
        help_context_id: "guides/export-disabled",
        media_shot: "view-3d",
        qa_shard: "shard-5",
        youtube_chapter: "ch7-manufacturing-variants",
    },
    FeatureSpec {
        id: "firmware-pinmap-export",
        title: "Firmware Pinmap Export (C Header, Rust Consts, Zephyr DTSI)",
        workspace: "global",
        unique_differentiator: true,
        guide_topic: "TODO:guides/firmware-export",
        help_context_id: "guides/automation",
        media_shot: "TODO:firmware-pinmap",
        qa_shard: "shard-5",
        youtube_chapter: "ch7-manufacturing-variants",
    },
    FeatureSpec {
        id: "kicad-import-and-hardware-diff",
        title: "KiCad Project Import & Visual Hardware Diff",
        workspace: "global",
        unique_differentiator: true,
        guide_topic: "TODO:guides/kicad-import",
        help_context_id: "panel/files",
        media_shot: "kicad-import",
        qa_shard: "shard-5",
        youtube_chapter: "ch8-hub-coop-ai",
    },
    FeatureSpec {
        id: "hub-sync-and-part-publishing",
        title: "Optional Hub 2.0: E2EE Project Sync, Co-op & Part Publishing",
        workspace: "global",
        unique_differentiator: true,
        guide_topic: "guides/project-sync",
        help_context_id: "guides/project-sync",
        media_shot: "hub-coop-programs",
        qa_shard: "shard-5",
        youtube_chapter: "ch8-hub-coop-ai",
    },
    FeatureSpec {
        id: "ai-assistant-and-mcp",
        title: "Optional Local/BYOK/EU-Sovereign AI Assistant & Live MCP",
        workspace: "global",
        unique_differentiator: true,
        guide_topic: "guides/ai-setup",
        help_context_id: "panel/assistant",
        media_shot: "TODO:ai-assistant-mcp",
        qa_shard: "shard-5",
        youtube_chapter: "ch8-hub-coop-ai",
    },
    FeatureSpec {
        id: "settings-units-and-updates",
        title: "Settings, Units, Offline Help (F1) & Signed Auto-Updates",
        workspace: "global",
        unique_differentiator: false,
        guide_topic: "guides/units",
        help_context_id: "panel/settings",
        media_shot: "TODO:settings-and-help",
        qa_shard: "shard-5",
        youtube_chapter: "ch9-outro",
    },
];

/// Map a UI command ID to its owning `[[feature]].id`.
fn feature_for_command(id: &str) -> &'static str {
    match id {
        "file.new"
        | "file.open"
        | "file.open-example"
        | "file.clear-recent"
        | "file.save"
        | "file.save-as"
        | "file.save-as-folder"
        | "file.share-zip"
        | "window.close"
        | "app.quit" => "welcome-and-project-files",

        "workspace.component"
        | "workspace.schematic"
        | "workspace.pcb"
        | "view.browser"
        | "view.fit"
        | "view.messages" => "workspaces-and-navigation",
        s if s.starts_with("list.") => "workspaces-and-navigation",

        "app.palette" | "app.palette-alt" | "app.shortcuts" => "command-palette-and-shortcuts",

        "edit.undo" | "edit.redo" | "edit.cut" | "edit.copy" | "edit.paste" | "edit.select-all" => {
            "undo-redo-and-clipboard"
        }

        "schematic.select"
        | "schematic.place"
        | "schematic.wire"
        | "schematic.junction"
        | "schematic.no-connect"
        | "schematic.rotate"
        | "schematic.mirror"
        | "schematic.label"
        | "schematic.power"
        | "schematic.note"
        | "schematic.line"
        | "schematic.rect"
        | "schematic.delete"
        | "schematic.split-wire"
        | "schematic.arc-corner"
        | "schematic.cancel" => "schematic-capture-and-wiring",
        s if s.starts_with("wire.") => "schematic-capture-and-wiring",

        "schematic.global-label"
        | "schematic.hierarchical-label"
        | "schematic.sheet-symbol"
        | "schematic.add-sheet" => "schematic-buses-and-harnesses",

        "schematic.annotate" => "schematic-annotation-and-erc",

        "file.export-schematic-pdf" => "schematic-pdf-printing",

        "view.issues" => "issues-panel-and-waivers",

        "component.new" | "component.open" | "component.publish" | "component.back"
        | "component.forward" | "schematic.resolve" => "part-editor-symbol-and-properties",
        s if s.starts_with("symbol.") => "part-editor-symbol-and-properties",

        s if s.starts_with("footprint.") => "part-editor-footprint-and-sketch",

        "library.sources" => "library-sources-and-catalog",

        "pcb.update" | "pcb.layout" | "pcb.select" | "pcb.place" | "pcb.rotate" | "pcb.delete"
        | "pcb.cancel" | "view.parts" => "update-pcb-and-placement",

        s if s.starts_with("pcb.align-") || s.starts_with("pcb.distribute-") => {
            "pcb-arrange-and-alignment"
        }

        "pcb.make-block" | "pcb.block-detail" => "layout-blocks-and-blueprints",

        "pcb.floorplan" | "pcb.floorplan-color-mode" => "floorplan-zones-and-corridors",

        "pcb.board-shape" => "parametric-board-shape-sketch",
        s if s.starts_with("shape.") => "parametric-board-shape-sketch",

        "pcb.dimension" | "pcb.dimension-cancel" | "pcb.dimension-delete" | "pcb.place-part" => {
            "board-dimensions-and-3d-parts"
        }

        "pcb.route" => "manual-routing-and-shove",
        s if s.starts_with("route.") => "manual-routing-and-shove",

        "pcb.via" | "pcb.fanout" => "vias-and-fanout",

        "pcb.high-speed" | "pcb.tune" | "pcb.tune-pairs" => "high-speed-pairs-and-tuning",
        s if s.starts_with("tune.") => "high-speed-pairs-and-tuning",

        "pcb.autoroute" | "pcb.unroute-board" | "pcb.report-stuck-route" => {
            "autorouter-and-stuck-route"
        }

        "pcb.fill" | "pcb.refill" | "pcb.keepout" => "copper-fills-and-keepouts",
        s if s.starts_with("fill.") => "copper-fills-and-keepouts",

        "pcb.text" => "board-silkscreen-and-text",

        "pcb.from-bottom" | "pcb.highlight-net" | "pcb.airwires" | "pcb.layer-focus" => {
            "pcb-layer-view-and-focus"
        }
        s if s.starts_with("pcb.layer.") || s.starts_with("pcb.layer-") => {
            "pcb-layer-view-and-focus"
        }

        "pcb.rules" | "pcb.stackup" | "pcb.net-classes" => "design-rules-and-net-classes",

        "pcb.3d" | "pcb.toggle-3d" | "view.front" | "view.back" | "view.left" | "view.right"
        | "view.top" | "view.bottom" | "view.iso" | "view.look" | "view.follow-net"
        | "view.selection" => "pcb-3d-viewport-and-peel",

        "pcb.pdn-heatmap" => "pdn-3d-heatmap",

        "pcb.variants" => "assembly-variants-and-bom",

        "pcb.production" => "production-odb-and-gerbers",

        "file.export" => "solidcraft-3d-export-and-assembly",

        "file.export-firmware" => "firmware-pinmap-export",

        "file.import-kicad" | "project.compare" => "kicad-import-and-hardware-diff",

        "project.sync" | "part.publish-hub" => "hub-sync-and-part-publishing",

        "assistant.toggle" | "app.connect-assistants" | "app.ai-mode" => "ai-assistant-and-mcp",

        "app.settings" | "app.help" | "help.back" | "help.forward" | "app.check-updates" => {
            "settings-units-and-updates"
        }

        _ => "settings-units-and-updates",
    }
}

/// Map a docked panel (`library/help/topics/panels/<stem>.md`) to its owning feature.
fn feature_for_panel(panel: &str) -> &'static str {
    match panel {
        "files" => "welcome-and-project-files",
        "browser" | "messages" | "properties" => "workspaces-and-navigation",
        "palette" | "keyboard-shortcuts" => "command-palette-and-shortcuts",
        "ribbon" => "undo-redo-and-clipboard",
        "schematic" => "schematic-capture-and-wiring",
        "issues" => "issues-panel-and-waivers",
        "component" => "part-editor-symbol-and-properties",
        "libraries" => "library-sources-and-catalog",
        "layout" => "update-pcb-and-placement",
        "model-3d" => "pcb-3d-viewport-and-peel",
        "assistant" => "ai-assistant-and-mcp",
        "settings" | "help" => "settings-units-and-updates",
        _ => "workspaces-and-navigation",
    }
}

/// Map a shipped generator bundle name to its owning feature.
fn feature_for_generator(generator: &str) -> &'static str {
    match generator {
        "chip" | "molded" | "electrolytic" | "gull-wing" | "tabbed" | "no-lead" | "grid"
        | "power-inductor" | "tht" | "module" | "smd-crystal" => "generators-ic-and-discrete",
        _ => "generators-connectors-and-hardware",
    }
}

/// Map a `FindingCode` domain prefix to its owning feature.
fn feature_for_finding_domain(domain: &str) -> &'static str {
    match domain {
        "assembly" | "interface" => "solidcraft-3d-export-and-assembly",
        "asset" | "component" | "definition" | "field" | "graphic" | "part" | "symbol" => {
            "part-editor-symbol-and-properties"
        }
        "binding" | "package_row" | "pinout" => "part-editor-pinout-and-mapping",
        "block" => "layout-blocks-and-blueprints",
        "board" => "design-rules-and-net-classes",
        "config" | "function" | "resource" | "rule" => "pin-mux-and-rhai-rules",
        "erc" | "instance" | "tie" => "schematic-annotation-and-erc",
        "fill" | "keepout" => "copper-fills-and-keepouts",
        "footprint" | "part_file" => "part-editor-footprint-and-sketch",
        "impedance" | "length" | "pair" | "reference_plane" => "high-speed-pairs-and-tuning",
        "import" => "kicad-import-and-hardware-diff",
        "layout" | "reference" => "board-dimensions-and-3d-parts",
        "library" => "library-sources-and-catalog",
        "marking" | "model" | "package" => "marking-3d-and-body-checks",
        "purchasing" | "variant" => "assembly-variants-and-bom",
        "text" => "board-silkscreen-and-text",
        "quantity_kind" => "settings-units-and-updates",
        _ => "design-rules-and-net-classes",
    }
}

/// Map an automation verb family (`crates/automation/src/session.rs`) to its owning feature.
fn feature_for_automation_family(family: &str) -> &'static str {
    match family {
        "project" => "welcome-and-project-files",
        "schematic" => "schematic-capture-and-wiring",
        "library" => "part-editor-symbol-and-properties",
        "block" => "layout-blocks-and-blueprints",
        "plan" => "floorplan-zones-and-corridors",
        "layout" => "update-pcb-and-placement",
        "rules" => "design-rules-and-net-classes",
        "view" => "pcb-3d-viewport-and-peel",
        "bom" => "assembly-variants-and-bom",
        "assembly" | "interface" => "solidcraft-3d-export-and-assembly",
        "firmware" => "firmware-pinmap-export",
        "kicad" => "kicad-import-and-hardware-diff",
        "assist" => "ai-assistant-and-mcp",
        "help" => "settings-units-and-updates",
        _ => "settings-units-and-updates",
    }
}

/// Build the full `MatrixFile` from the walked registries, optionally preserving
/// existing `qa_status` overrides from a previous `docs/feature-matrix.toml`.
fn build_matrix(reg: &WalkedRegistries, existing_qa: &BTreeMap<String, String>) -> MatrixFile {
    let mut rows: BTreeMap<String, FeatureRow> = BTreeMap::new();
    let mut order: Vec<String> = Vec::with_capacity(FEATURE_SPECS.len());

    for spec in FEATURE_SPECS {
        let qa_status = existing_qa
            .get(spec.id)
            .cloned()
            .unwrap_or_else(|| "pending".to_owned());
        order.push(spec.id.to_owned());
        rows.insert(
            spec.id.to_owned(),
            FeatureRow {
                id: spec.id.to_owned(),
                title: spec.title.to_owned(),
                workspace: spec.workspace.to_owned(),
                unique_differentiator: spec.unique_differentiator,
                commands: Vec::new(),
                panels: Vec::new(),
                generators: Vec::new(),
                finding_domains: Vec::new(),
                automation_families: Vec::new(),
                guide_topic: spec.guide_topic.to_owned(),
                help_context_id: spec.help_context_id.to_owned(),
                media_shot: spec.media_shot.to_owned(),
                qa_shard: spec.qa_shard.to_owned(),
                qa_status,
                youtube_chapter: spec.youtube_chapter.to_owned(),
            },
        );
    }

    for cmd in &reg.ui_commands {
        if let Some(row) = rows.get_mut(feature_for_command(cmd)) {
            row.commands.push(cmd.clone());
        }
    }
    for panel in &reg.panels {
        if let Some(row) = rows.get_mut(feature_for_panel(panel)) {
            row.panels.push(panel.clone());
        }
    }
    for generator in &reg.generators {
        if let Some(row) = rows.get_mut(feature_for_generator(generator)) {
            row.generators.push(generator.clone());
        }
    }
    for domain in &reg.finding_domains {
        if let Some(row) = rows.get_mut(feature_for_finding_domain(domain)) {
            row.finding_domains.push(domain.clone());
        }
    }
    for family in &reg.automation_families {
        if let Some(row) = rows.get_mut(feature_for_automation_family(family)) {
            row.automation_families.push(family.clone());
        }
    }

    let features: Vec<FeatureRow> = order
        .into_iter()
        .filter_map(|id| rows.remove(&id))
        .collect();

    MatrixFile {
        meta: MatrixMeta {
            schema_version: 1,
            walked_ui_commands: reg.ui_commands.len(),
            walked_panels: reg.panels.len(),
            walked_core_operations: reg.core_operations.len(),
            walked_core_queries: reg.core_queries.len(),
            walked_automation_verbs: reg.automation_verbs.len(),
            walked_generators: reg.generators.len(),
            walked_finding_domains: reg.finding_domains.len(),
            walked_guides: reg.guides.len(),
            walked_media_shots: reg.media_shots.len(),
        },
        features,
    }
}

fn format_matrix_toml(matrix: &MatrixFile) -> Result<String> {
    let body = toml::to_string_pretty(matrix)?;
    let mut out = String::with_capacity(body.len() + 256);
    writeln!(
        out,
        "# Sparksmith Master Feature Matrix — generated and verified by `cargo xtask feature-audit`."
    )?;
    writeln!(
        out,
        "# Every UI command, docked panel, shipped WASM generator, FindingCode domain, and automation"
    )?;
    writeln!(
        out,
        "# family in the codebase is mapped to a `[[feature]]` entry below (0 orphans enforced in CI)."
    )?;
    writeln!(out)?;
    out.push_str(&body);
    Ok(out)
}

/// `cargo xtask feature-audit --generate`
fn generate(repo_root: &Path) -> Result<()> {
    let reg = walk_registries(repo_root)?;
    let path = repo_root.join(MATRIX_REL);

    let mut existing_qa = BTreeMap::new();
    if path.is_file()
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(prev) = toml::from_str::<MatrixFile>(&text)
    {
        for f in prev.features {
            existing_qa.insert(f.id, f.qa_status);
        }
    }

    let matrix = build_matrix(&reg, &existing_qa);
    let rendered = format_matrix_toml(&matrix)?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, rendered)?;
    eprintln!(
        "feature-audit: wrote {} ({} features)",
        MATRIX_REL,
        matrix.features.len()
    );
    check_with(repo_root, false)
}

/// `cargo xtask feature-audit --check [--strict]`
pub(crate) fn check_with(repo_root: &Path, strict: bool) -> Result<()> {
    let reg = walk_registries(repo_root)?;
    let path = repo_root.join(MATRIX_REL);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "cannot read {} ({e}); run `cargo xtask feature-audit --generate`",
            path.display()
        )
    })?;
    let matrix: MatrixFile =
        toml::from_str(&text).map_err(|e| format!("{}: invalid TOML: {e}", path.display()))?;

    let mut errors: Vec<String> = Vec::new();
    let mut seen_ids = BTreeSet::new();
    let mut mapped_commands = BTreeSet::new();
    let mut mapped_panels = BTreeSet::new();
    let mut mapped_generators = BTreeSet::new();
    let mut mapped_domains = BTreeSet::new();
    let mut mapped_auto = BTreeSet::new();

    let mut existing_guides = 0usize;
    let mut missing_guides: Vec<(&str, &str)> = Vec::new();
    let mut existing_shots = 0usize;
    let mut missing_shots: Vec<(&str, &str)> = Vec::new();
    let mut differentiators = 0usize;

    for f in &matrix.features {
        if !seen_ids.insert(f.id.as_str()) {
            errors.push(format!("duplicate feature id '{}'", f.id));
        }
        if !matches!(
            f.qa_shard.as_str(),
            "shard-1" | "shard-2" | "shard-3" | "shard-4" | "shard-5"
        ) {
            errors.push(format!(
                "feature '{}' has invalid qa_shard '{}'",
                f.id, f.qa_shard
            ));
        }
        if !matches!(f.qa_status.as_str(), "pending" | "pass" | "fail") {
            errors.push(format!(
                "feature '{}' has invalid qa_status '{}'",
                f.id, f.qa_status
            ));
        }
        if f.unique_differentiator {
            differentiators += 1;
        }
        for c in &f.commands {
            mapped_commands.insert(c.as_str());
        }
        for p in &f.panels {
            mapped_panels.insert(p.as_str());
        }
        for g in &f.generators {
            mapped_generators.insert(g.as_str());
        }
        for d in &f.finding_domains {
            mapped_domains.insert(d.as_str());
        }
        for a in &f.automation_families {
            mapped_auto.insert(a.as_str());
        }

        if let Some(todo_guide) = f.guide_topic.strip_prefix("TODO:") {
            missing_guides.push((f.id.as_str(), todo_guide));
            if strict {
                errors.push(format!(
                    "feature '{}' has undocumented guide_topic '{}'",
                    f.id, f.guide_topic
                ));
            }
        } else if !reg.guides.contains(&f.guide_topic) {
            errors.push(format!(
                "feature '{}' references unknown guide_topic '{}' (not in library/help/topics/guides/)",
                f.id, f.guide_topic
            ));
        } else {
            existing_guides += 1;
        }

        if let Some(todo_shot) = f.media_shot.strip_prefix("TODO:") {
            missing_shots.push((f.id.as_str(), todo_shot));
            if strict {
                errors.push(format!(
                    "feature '{}' has unrecorded media_shot '{}'",
                    f.id, f.media_shot
                ));
            }
        } else if !reg.media_shots.contains(&f.media_shot) {
            errors.push(format!(
                "feature '{}' references unknown media_shot '{}' (not in xtask/src/record_website.rs)",
                f.id, f.media_shot
            ));
        } else {
            existing_shots += 1;
        }
    }

    // Check ZERO orphaned items across all authoritative code-level registries.
    let orphaned_commands: Vec<&String> = reg
        .ui_commands
        .iter()
        .filter(|c| !mapped_commands.contains(c.as_str()))
        .collect();
    let orphaned_panels: Vec<&String> = reg
        .panels
        .iter()
        .filter(|p| !mapped_panels.contains(p.as_str()))
        .collect();
    let orphaned_generators: Vec<&String> = reg
        .generators
        .iter()
        .filter(|g| !mapped_generators.contains(g.as_str()))
        .collect();
    let orphaned_domains: Vec<&String> = reg
        .finding_domains
        .iter()
        .filter(|d| !mapped_domains.contains(d.as_str()))
        .collect();
    let orphaned_auto: Vec<&String> = reg
        .automation_families
        .iter()
        .filter(|a| !mapped_auto.contains(a.as_str()))
        .collect();

    if !orphaned_commands.is_empty() {
        errors.push(format!(
            "{} orphaned UI command(s) not mapped in {MATRIX_REL}: {:?}",
            orphaned_commands.len(),
            orphaned_commands
        ));
    }
    if !orphaned_panels.is_empty() {
        errors.push(format!(
            "{} orphaned panel(s) not mapped in {MATRIX_REL}: {:?}",
            orphaned_panels.len(),
            orphaned_panels
        ));
    }
    if !orphaned_generators.is_empty() {
        errors.push(format!(
            "{} orphaned shipped generator(s) not mapped in {MATRIX_REL}: {:?}",
            orphaned_generators.len(),
            orphaned_generators
        ));
    }
    if !orphaned_domains.is_empty() {
        errors.push(format!(
            "{} orphaned FindingCode domain(s) not mapped in {MATRIX_REL}: {:?}",
            orphaned_domains.len(),
            orphaned_domains
        ));
    }
    if !orphaned_auto.is_empty() {
        errors.push(format!(
            "{} orphaned automation verb family(ies) not mapped in {MATRIX_REL}: {:?}",
            orphaned_auto.len(),
            orphaned_auto
        ));
    }

    // Also flag stale references in docs/feature-matrix.toml that no longer exist in code.
    let stale_commands: Vec<&&str> = mapped_commands
        .iter()
        .filter(|c| !reg.ui_commands.contains(**c))
        .collect();
    let stale_generators: Vec<&&str> = mapped_generators
        .iter()
        .filter(|g| !reg.generators.contains(**g))
        .collect();
    let stale_domains: Vec<&&str> = mapped_domains
        .iter()
        .filter(|d| !reg.finding_domains.contains(**d))
        .collect();
    if !stale_commands.is_empty() {
        errors.push(format!(
            "stale UI command(s) in {MATRIX_REL} no longer in codebase: {:?}",
            stale_commands
        ));
    }
    if !stale_generators.is_empty() {
        errors.push(format!(
            "stale generator(s) in {MATRIX_REL} no longer shipped: {:?}",
            stale_generators
        ));
    }
    if !stale_domains.is_empty() {
        errors.push(format!(
            "stale FindingCode domain(s) in {MATRIX_REL} no longer in codebase: {:?}",
            stale_domains
        ));
    }

    // Print crisp coverage report.
    println!("=== Sparksmith Feature Audit Coverage Report ===");
    println!(
        "Features:            {} total ({} unique_differentiator)",
        matrix.features.len(),
        differentiators
    );
    println!(
        "Registry 1 (UI cmds):      {}/{} mapped ({} orphaned)",
        reg.ui_commands.len() - orphaned_commands.len(),
        reg.ui_commands.len(),
        orphaned_commands.len()
    );
    println!(
        "Registry 2 (Panels/WS):    {}/{} panels mapped ({} orphaned), {} workspaces, {} PCB dialogs",
        reg.panels.len() - orphaned_panels.len(),
        reg.panels.len(),
        orphaned_panels.len(),
        reg.workspaces.len(),
        reg.dialogs.len()
    );
    println!(
        "Registry 3 (Core/Auto):    {} Operations, {} Queries, {} verbs across {}/{} families ({} orphaned)",
        reg.core_operations.len(),
        reg.core_queries.len(),
        reg.automation_verbs.len(),
        reg.automation_families.len() - orphaned_auto.len(),
        reg.automation_families.len(),
        orphaned_auto.len()
    );
    println!(
        "Registry 4 (Generators):   {}/{} shipped bundles mapped ({} orphaned)",
        reg.generators.len() - orphaned_generators.len(),
        reg.generators.len(),
        orphaned_generators.len()
    );
    println!(
        "Registry 5 (Verification): {}/{} FindingCode domains mapped across {} codes ({} orphaned)",
        reg.finding_domains.len() - orphaned_domains.len(),
        reg.finding_domains.len(),
        reg.finding_code_count,
        orphaned_domains.len()
    );
    println!(
        "Registry 6 (Guides):       {} features with existing guides, {} missing (TODO) [{} guides in repo]",
        existing_guides,
        missing_guides.len(),
        reg.guides.len()
    );
    println!(
        "Registry 6 (Media shots):  {} features with existing shots, {} missing (TODO) [{} shots in record_website.rs]",
        existing_shots,
        missing_shots.len(),
        reg.media_shots.len()
    );
    if !missing_guides.is_empty() {
        println!("Undocumented features (missing guide_topic):");
        for (fid, target) in &missing_guides {
            println!("  - {fid} -> {target}");
        }
    }
    if !missing_shots.is_empty() {
        println!("Unrecorded features (missing media_shot):");
        for (fid, target) in &missing_shots {
            println!("  - {fid} -> {target}");
        }
    }

    if !errors.is_empty() {
        return Err(format!(
            "feature-audit failed with {} error(s):\n  - {}",
            errors.len(),
            errors.join("\n  - ")
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walks_all_six_registries_and_verifies_zero_orphans() -> Result<()> {
        let repo = root()?;
        let reg = walk_registries(&repo)?;
        assert!(
            reg.ui_commands.len() >= 150,
            "expected >= 150 UI commands, got {}",
            reg.ui_commands.len()
        );
        assert!(
            reg.generators.len() >= 20,
            "expected >= 20 shipped generators, got {}",
            reg.generators.len()
        );
        assert!(
            reg.finding_domains.len() >= 35,
            "expected >= 35 FindingCode domains, got {}",
            reg.finding_domains.len()
        );
        assert!(
            reg.core_operations.len() >= 10 && reg.core_queries.len() >= 40,
            "expected core Operation/Query variants"
        );
        assert!(
            reg.automation_verbs.len() >= 80,
            "expected >= 80 automation verbs, got {}",
            reg.automation_verbs.len()
        );
        assert!(
            !reg.guides.is_empty() && !reg.media_shots.is_empty(),
            "expected guides and record_website shots"
        );
        check_with(&repo, false)?;
        Ok(())
    }
}
