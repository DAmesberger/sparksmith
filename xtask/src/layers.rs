//! Dependency boundaries between workspace crates, checked from `cargo metadata`.
//!
//! Layers (a crate may depend only on strictly lower workspace layers):
//! - 0 `sparksmith-units-derive`: the core's compile-time derive of the
//!   millimetre wire form of its nanometre records.
//! - 1 `sparksmith-core`: document, commands, engine. Pure: no files, UI or Solidcraft.
//!   `sparksmith-items`: the item layouts a plugin shows, their answers and
//!   drawings (serde only), read by the automation session and drawn by the UI toolkit.
//! - 2 `sparksmith-io`: file effects. `sparksmith-help-search`: the one help search
//!   over the core's help index (full text and embeddings; it reads no files). `sparksmith-kicad`: KiCad board import over the
//!   command engine (it reads the bytes it is given). `sparksmith-solidcraft`: native 3D via `solidcraft-engine` only.
//!   `sparksmith-firmware`: firmware pin-configuration emitters over the core IR (slice C4).
//!   `sparksmith-update`: the update check and the in-place update (its own HTTPS
//!   client, to GitHub only).
//! - 3 `sparksmith-automation`: headless session, JSON-lines and MCP transports, and
//!   the live channel into the open window over `solidcraft-control`.
//! - 4 `sparksmith-assist`: AI-assisted part design over the automation session
//!   (the HTTP client of the models and registries; `sparksmith-update` has its own, for GitHub).
//! - 4 `sparksmith-route-infer`: GPU inference of the learned routing prior
//!   (`wgpu` compute and `pollster` only, no window or UI crates), behind the
//!   core's `PortalPriorBackend`.
//! - 4 `sparksmith-ui`: the UI toolkit, seeded from SolidCraft's MIT/Apache interface code (kit, tokens, icons,
//!   fonts) as of `a34756830`, vendored for the desktop app only.
//! - 5 apps: `sparksmith` (desktop UI) and `sparksmith-cli`.
//!
//! `sparksmith-fabcheck` (production files read back and compared) is a leaf
//! the core ships, so that every export reads its own files back; other crates
//! may use it as a dev-dependency only; `xtask` uses it directly.
//!
//! `sparksmith-hub-contract` (the wire contract with Sparksmith Hub
//! library: routes, documents, limits, hashes, sign-in) is a leaf, so a
//! parts server can build against it without the editor; the core uses its
//! identities and bounds.
//!
//! Generator plugins sit beside the layers:
//! - `sparksmith-generator-abi` is a leaf: wire types any crate may use; it
//!   depends on no workspace crate.
//! - `sparksmith-generators` (layer 1, beside the core: it depends on the ABI
//!   only) runs modules, so `sparksmith-io` can check a project's generated
//!   parts on load; `sparksmith-generators-probe` (layer 3) is a test module
//!   nothing may depend on.
//! - Generator crates (`sparksmith-gen-*`, built to wasm) depend on
//!   `sparksmith-generator-sdk` and the ABI only, and nothing depends on them;
//!   only they may depend on the SDK.
use crate::{Result, root};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use syn::visit::Visit;

const LAYERS: &[(&str, u8)] = &[
    ("sparksmith-units-derive", 0),
    ("sparksmith-core", 1),
    ("sparksmith-items", 1),
    ("sparksmith-io", 2),
    ("sparksmith-help-search", 2),
    ("sparksmith-kicad", 2),
    ("sparksmith-update", 2),
    ("sparksmith-assembly", 2),
    ("sparksmith-firmware", 2),
    ("sparksmith-solidcraft", 3),
    ("sparksmith-generators", 1),
    ("sparksmith-script", 1),
    ("sparksmith-generators-probe", 4),
    ("sparksmith-automation", 4),
    ("sparksmith-assist", 5),
    ("sparksmith-ui", 5),
    ("sparksmith-route-infer", 5),
    ("sparksmith-cli", 6),
    ("sparksmith-agent-bench", 6),
    ("sparksmith-plugin-bench", 6),
    ("sparksmith", 6),
];

/// Window, GPU, dialog and executor crates belong to the desktop app only.
const UI_CRATES: &[&str] = &[
    "egui",
    "eframe",
    "egui-wgpu",
    "wgpu",
    "winit",
    "rfd",
    "pollster",
    "solidcraft-viewport-gpu",
    "solidcraft-viewport-egui",
    "solidcraft-ui-registry",
    "solidcraft-ui-text",
];

/// The crates that may depend on UI crates: the desktop app and its UI toolkit (sparksmith-ui).
const UI_USERS: &[&str] = &["sparksmith", "sparksmith-ui"];

/// Headless GPU compute: these crates may use `wgpu` and `pollster` (and no
/// other UI crate) for compute shaders.
const GPU_COMPUTE_USERS: &[&str] = &["sparksmith-route-infer"];
const GPU_COMPUTE_CRATES: &[&str] = &["wgpu", "pollster"];

fn ui_allowed(name: &str, dep: &str) -> bool {
    UI_USERS.contains(&name)
        || (GPU_COMPUTE_USERS.contains(&name) && GPU_COMPUTE_CRATES.contains(&dep))
}

/// The core stays pure so it compiles and runs unchanged on wasm.
const CORE_FORBIDDEN: &[&str] = &[
    "tempfile",
    "cap-std",
    "walkdir",
    "fs2",
    "fs4",
    "dirs",
    "directories",
    "ureq",
    "reqwest",
    "hyper",
    "tokio",
];

/// Pure crates whose production sources may not invoke `std::fs`, `std::net`,
/// or `std::process`.
const PURE_CRATE_SRCS: &[(&str, &str)] = &[
    ("sparksmith-core", "crates/editor-core/src"),
    ("sparksmith-firmware", "crates/firmware/src"),
];

const FORBIDDEN_STD_IO_MODULES: &[&str] = &["fs", "net", "process"];

/// Leaf crates: below every layer, depending on no workspace crate.
const LEAVES: &[&str] = &["sparksmith-generator-abi", READERS, HUB_CONTRACT];
/// The wire contract with Sparksmith Hub (`docs/hub-contract.md`).
const HUB_CONTRACT: &str = "sparksmith-hub-contract";
/// The verification readers (Gerber, Excellon, comparison): a leaf the core
/// ships (`fabrication::readback`), so the check before an export is one;
/// other workspace crates may use it only as a dev-dependency.
const READERS: &str = "sparksmith-fabcheck";
/// The toolkit generator modules are written with.
const SDK: &str = "sparksmith-generator-sdk";
/// Test modules nothing may depend on.
const TEST_MODULES: &[&str] = &["sparksmith-generators-probe"];

fn is_generator(name: &str) -> bool {
    name.starts_with("sparksmith-gen-")
}

/// The generator-plugin rules for `name` depending on `dep`.
fn generator_rule(name: &str, dep: &str) -> Option<String> {
    if is_generator(name) && dep != SDK && !LEAVES.contains(&dep) {
        return Some(format!(
            "{name} depends on {dep}; a generator depends on {SDK} and the ABI only"
        ));
    }
    if LEAVES.contains(&name) && is_workspace(dep) {
        return Some(format!(
            "{name} depends on {dep}; a leaf crate depends on no workspace crate"
        ));
    }
    if name == SDK && is_workspace(dep) && !LEAVES.contains(&dep) {
        return Some(format!("{SDK} depends on {dep}; it may use the ABI only"));
    }
    if dep == SDK && !is_generator(name) {
        return Some(format!(
            "{name} depends on {SDK}; only generator crates may"
        ));
    }
    if is_generator(dep) {
        return Some(format!(
            "{name} depends on generator {dep}; modules are loaded as data, never linked"
        ));
    }
    if TEST_MODULES.contains(&dep) {
        return Some(format!("{name} depends on test module {dep}"));
    }
    None
}

fn is_workspace(name: &str) -> bool {
    layer(name).is_some() || LEAVES.contains(&name) || name == SDK || is_generator(name)
}

fn layer(name: &str) -> Option<u8> {
    LAYERS.iter().find(|(n, _)| *n == name).map(|(_, l)| *l)
}

/// Workspace crates that may sit on the Solidcraft boundary.
const SOLIDCRAFT_BOUNDARIES: &[&str] = &[
    "sparksmith-solidcraft",
    "sparksmith-automation",
    "sparksmith",
    "sparksmith-ui",
];

fn is_solidcraft_crate(dep: &str) -> bool {
    dep.starts_with("solidcraft-") || dep.starts_with("solidcore-") || dep.starts_with("truck-")
}

fn allowed_solidcraft(name: &str, dep: &str) -> bool {
    matches!(
        (name, dep),
        (
            "sparksmith-solidcraft",
            "solidcraft-engine" | "solidcraft-color" | "solidcraft-viewport" | "solidcore-record"
        ) | (
            "sparksmith",
            "solidcraft-viewport-gpu" | "solidcraft-viewport-egui"
        ) | (
            "sparksmith-ui",
            "solidcraft-ui-registry"
                | "solidcraft-ui-text"
                | "solidcraft-color"
                | "solidcraft-geom"
                | "solidcraft-viewport"
                | "solidcraft-viewport-gpu"
                | "solidcraft-viewport-egui"
                | "solidcore-record"
        ) | ("sparksmith-automation", "solidcraft-control")
    )
}

pub fn check() -> Result<()> {
    let repo_root = root()?;
    let result = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["metadata", "--locked", "--format-version", "1"])
        .current_dir(&repo_root)
        .output()?;
    if !result.status.success() {
        return Err(String::from_utf8_lossy(&result.stderr).into_owned().into());
    }
    let data: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    let mut violations = check_metadata(&data)?;
    for (crate_name, rel_src) in PURE_CRATE_SRCS {
        let src = repo_root.join(rel_src);
        if src.is_dir() {
            violations.extend(check_pure_core_source(&src, crate_name)?);
        }
    }
    violations.sort();
    violations.dedup();
    if violations.is_empty() {
        eprintln!("workspace dependency boundaries passed");
        Ok(())
    } else {
        Err(violations.join("\n").into())
    }
}

/// Scan production `.rs` files under `src_dir` for forbidden `std::{fs,net,process}`
/// references (ignoring `#[cfg(test)]` / `test-fixtures` blocks and `tests/`).
pub(crate) fn check_pure_core_source(src_dir: &Path, crate_name: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    collect_non_test_rs(src_dir, &mut files)?;
    let repo_root = root().ok();
    let mut violations = Vec::new();
    for path in files {
        let text = std::fs::read_to_string(&path)?;
        let label = repo_root
            .as_deref()
            .and_then(|r| path.strip_prefix(r).ok())
            .unwrap_or(&path)
            .display()
            .to_string();
        for hit in find_forbidden_std_io_in_source(&text)? {
            violations.push(format!(
                "{label}: pure crate `{crate_name}` uses forbidden `{hit}`; file/network/process effects belong outside core"
            ));
        }
    }
    Ok(violations)
}

fn collect_non_test_rs(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.collect::<std::io::Result<_>>()?;
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        if name == "tests" || name == "tests.rs" {
            continue;
        }
        if path.is_dir() {
            collect_non_test_rs(&path, files)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

fn is_test_or_fixture_cfg(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        let tokens = attr
            .meta
            .require_list()
            .map(|list| list.tokens.to_string())
            .unwrap_or_default();
        tokens.contains("test")
    })
}

fn find_forbidden_std_io_in_source(source: &str) -> Result<Vec<String>> {
    let ast = syn::parse_file(source)?;
    let mut visitor = PureIoVisitor {
        hits: BTreeSet::new(),
    };
    visitor.visit_file(&ast);
    Ok(visitor.hits.into_iter().collect())
}

struct PureIoVisitor {
    hits: BTreeSet<String>,
}

impl PureIoVisitor {
    fn check_use_tree(&mut self, tree: &syn::UseTree, prefix: &[String]) {
        match tree {
            syn::UseTree::Path(p) => {
                let mut next = prefix.to_vec();
                next.push(p.ident.to_string());
                self.record_if_forbidden(&next);
                self.check_use_tree(&p.tree, &next);
            }
            syn::UseTree::Name(n) => {
                let mut next = prefix.to_vec();
                next.push(n.ident.to_string());
                self.record_if_forbidden(&next);
            }
            syn::UseTree::Rename(r) => {
                let mut next = prefix.to_vec();
                next.push(r.ident.to_string());
                self.record_if_forbidden(&next);
            }
            syn::UseTree::Group(g) => {
                for item in &g.items {
                    self.check_use_tree(item, prefix);
                }
            }
            syn::UseTree::Glob(_) => {}
        }
    }

    fn record_if_forbidden(&mut self, segs: &[String]) {
        if segs.len() >= 2
            && segs[0] == "std"
            && FORBIDDEN_STD_IO_MODULES.contains(&segs[1].as_str())
        {
            self.hits.insert(format!("std::{}", segs[1]));
        }
        if segs.len() >= 4
            && segs[0] == "std"
            && segs[1] == "os"
            && matches!(segs[2].as_str(), "unix" | "windows")
            && matches!(segs[3].as_str(), "fs" | "net" | "process")
        {
            self.hits
                .insert(format!("std::os::{}::{}", segs[2], segs[3]));
        }
    }
}

impl<'ast> Visit<'ast> for PureIoVisitor {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_test_or_fixture_cfg(&item.attrs) {
            return;
        }
        syn::visit::visit_item_mod(self, item);
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if is_test_or_fixture_cfg(&item.attrs) {
            return;
        }
        syn::visit::visit_item_fn(self, item);
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if is_test_or_fixture_cfg(&item.attrs) {
            return;
        }
        syn::visit::visit_item_impl(self, item);
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if is_test_or_fixture_cfg(&item.attrs) {
            return;
        }
        self.check_use_tree(&item.tree, &[]);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        self.record_if_forbidden(&segs);
        syn::visit::visit_path(self, path);
    }
}

fn check_metadata(data: &serde_json::Value) -> Result<Vec<String>> {
    let packages = data
        .get("packages")
        .and_then(serde_json::Value::as_array)
        .ok_or("metadata has no packages")?;
    let members: BTreeSet<&str> = data
        .get("workspace_members")
        .and_then(serde_json::Value::as_array)
        .ok_or("metadata has no workspace_members")?
        .iter()
        .filter_map(serde_json::Value::as_str)
        .collect();
    let names_by_id: BTreeMap<&str, &str> = packages
        .iter()
        .filter_map(|p| Some((p.get("id")?.as_str()?, p.get("name")?.as_str()?)))
        .collect();
    let mut normal_deps: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    if let Some(nodes) = data
        .get("resolve")
        .and_then(|r| r.get("nodes"))
        .and_then(serde_json::Value::as_array)
    {
        for node in nodes {
            let Some(id) = node.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let mut edges = Vec::new();
            if let Some(deps) = node.get("deps").and_then(serde_json::Value::as_array) {
                for dep in deps {
                    let is_normal = dep
                        .get("dep_kinds")
                        .and_then(serde_json::Value::as_array)
                        .is_some_and(|kinds| {
                            kinds
                                .iter()
                                .any(|k| k.get("kind").is_none_or(serde_json::Value::is_null))
                        });
                    if is_normal
                        && let Some(pkg) = dep.get("pkg").and_then(serde_json::Value::as_str)
                    {
                        edges.push(pkg);
                    }
                }
            }
            normal_deps.insert(id, edges);
        }
    }
    let mut violations = Vec::new();
    for package in packages {
        let id = package
            .get("id")
            .and_then(serde_json::Value::as_str)
            .ok_or("package has no id")?;
        if !members.contains(id) {
            continue;
        }
        let name = package
            .get("name")
            .and_then(serde_json::Value::as_str)
            .ok_or("package has no name")?;
        if name == "xtask" {
            continue;
        }
        let outside_layers = LEAVES.contains(&name) || name == SDK || is_generator(name);
        let own = layer(name);
        if own.is_none() && !outside_layers {
            return Err(format!("classify new workspace package {name} in xtask layers").into());
        }
        let dependencies = package
            .get("dependencies")
            .and_then(serde_json::Value::as_array)
            .ok_or("package has no dependencies")?;
        let pure = matches!(name, "sparksmith-core" | "sparksmith-firmware");
        for dependency in dependencies {
            let dep = dependency
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or("dependency has no name")?;
            let dev = dependency.get("kind").and_then(serde_json::Value::as_str) == Some("dev");
            if let Some(problem) = generator_rule(name, dep) {
                violations.push(problem);
            }
            if dep == READERS && !dev && name != "sparksmith-core" {
                violations.push(format!(
                    "{name} depends on {READERS}; only the core ships it, others use it as a dev-dependency"
                ));
            }
            if let (Some(own), Some(other)) = (own, layer(dep))
                && other >= own
            {
                violations.push(format!(
                    "{name} (layer {own}) depends on {dep} (layer {other}); depend only on lower layers"
                ));
            }
            if UI_CRATES.contains(&dep) && !ui_allowed(name, dep) {
                violations.push(format!(
                    "{name} depends on UI crate {dep}; only the desktop app and its UI toolkit (sparksmith-ui) may"
                ));
            }
            // The firmware emitters are pure text over the core IR, like
            // the core itself (slice C4).
            if pure && !dev && CORE_FORBIDDEN.contains(&dep) {
                violations.push(format!(
                    "{name} depends on {dep}; file effects belong to sparksmith-io"
                ));
            }
            if is_solidcraft_crate(dep) && !allowed_solidcraft(name, dep) {
                violations.push(format!(
                    "{name} depends on {dep}; Solidcraft is reached through sparksmith-solidcraft (engine, colour, viewport shading models), sparksmith-automation (control channel), the app (viewport pipelines and paint callbacks) or sparksmith-ui (widget registry, interface text, geometry, viewport) only"
                ));
            }
        }
        // Transitive normal dependency checks on the resolved graph: catch
        // forbidden UI, file-effect, or Solidcraft/Solidcore crates pulled in
        // indirectly through a third-party dependency.
        let mut seen = BTreeSet::new();
        let mut queue: Vec<&str> = normal_deps.get(id).cloned().unwrap_or_default();
        while let Some(dep_id) = queue.pop() {
            if !seen.insert(dep_id) {
                continue;
            }
            let Some(&dep_name) = names_by_id.get(dep_id) else {
                continue;
            };
            // `solidcraft-engine` internally pulls `solidcraft-ui-text` (pure
            // font/shaping helpers, no egui/windowing), so only forbid it as a
            // direct dependency of non-UI crates above.
            if UI_CRATES.contains(&dep_name)
                && dep_name != "solidcraft-ui-text"
                && !ui_allowed(name, dep_name)
            {
                violations.push(format!(
                    "{name} transitively depends on UI crate {dep_name}; only the desktop app and its UI toolkit (sparksmith-ui) may"
                ));
            }
            if pure && CORE_FORBIDDEN.contains(&dep_name) {
                violations.push(format!(
                    "{name} transitively depends on {dep_name}; file effects belong to sparksmith-io"
                ));
            }
            if let Some(next) = normal_deps.get(dep_id) {
                queue.extend(next.iter().copied());
            }
        }
        if !SOLIDCRAFT_BOUNDARIES.contains(&name) {
            let mut seen = BTreeSet::new();
            let mut queue: Vec<&str> = normal_deps.get(id).cloned().unwrap_or_default();
            while let Some(dep_id) = queue.pop() {
                if !seen.insert(dep_id) {
                    continue;
                }
                let Some(&dep_name) = names_by_id.get(dep_id) else {
                    continue;
                };
                if SOLIDCRAFT_BOUNDARIES.contains(&dep_name) {
                    continue;
                }
                if is_solidcraft_crate(dep_name) {
                    violations.push(format!(
                        "{name} transitively depends on {dep_name} outside the Solidcraft boundary crates"
                    ));
                }
                if let Some(next) = normal_deps.get(dep_id) {
                    queue.extend(next.iter().copied());
                }
            }
        }
    }
    violations.sort();
    violations.dedup();
    Ok(violations)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolved_graph_catches_transitive_ui_and_solidcore_bypasses() -> Result<()> {
        let pkg = |id: &str, name: &str, deps: Vec<&str>| {
            json!({
                "id": id,
                "name": name,
                "dependencies": deps.into_iter().map(|d| json!({"name": d, "kind": Value::Null})).collect::<Vec<_>>(),
            })
        };
        use serde_json::Value;
        let dep = |id: &str| json!({"pkg": id, "dep_kinds": [{"kind": Value::Null}]});
        let metadata = json!({
            "workspace_members": ["core", "cli"],
            "packages": [
                pkg("core", "sparksmith-core", vec!["helper"]),
                pkg("cli", "sparksmith-cli", vec!["bridge"]),
                pkg("helper", "third-party-helper", vec!["egui", "tempfile"]),
                pkg("bridge", "third-party-bridge", vec!["solidcore-record"]),
                pkg("egui", "egui", vec![]),
                pkg("tempfile", "tempfile", vec![]),
                pkg("solidcore", "solidcore-record", vec![]),
            ],
            "resolve": {
                "nodes": [
                    {"id": "core", "deps": [dep("helper")]},
                    {"id": "cli", "deps": [dep("bridge")]},
                    {"id": "helper", "deps": [dep("egui"), dep("tempfile")]},
                    {"id": "bridge", "deps": [dep("solidcore")]},
                    {"id": "egui", "deps": []},
                    {"id": "tempfile", "deps": []},
                    {"id": "solidcore", "deps": []},
                ]
            }
        });
        let violations = check_metadata(&metadata)?;
        assert!(
            violations
                .iter()
                .any(|v| v.contains("sparksmith-core") && v.contains("egui")),
            "{violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("sparksmith-core") && v.contains("tempfile")),
            "{violations:?}"
        );
        assert!(
            violations
                .iter()
                .any(|v| v.contains("sparksmith-cli") && v.contains("solidcore-record")),
            "{violations:?}"
        );
        Ok(())
    }

    #[test]
    fn pure_core_source_gate_catches_std_fs_net_process_outside_tests() -> Result<()> {
        let bad = r#"
            use std::fs::File;
            use std::{io, net::TcpStream};
            fn leak() {
                let _ = std::fs::read("x");
                let _ = std::process::Command::new("sh");
                let _ = File::open("y");
                let _ = io::Error::other("z");
                let _ = std::marker::PhantomData::<TcpStream>;
            }
            #[cfg(test)]
            mod tests {
                fn allowed() {
                    let _ = std::fs::read("ok");
                }
            }
            #[cfg(any(test, feature = "test-fixtures"))]
            mod fixture {
                fn allowed_fixture() {
                    let _ = std::fs::read_to_string("ok");
                }
            }
        "#;
        let hits = find_forbidden_std_io_in_source(bad)?;
        assert_eq!(hits, vec!["std::fs", "std::net", "std::process"]);

        let clean = r#"
            use std::path::Path;
            fn name(p: &Path) -> Option<&str> {
                p.file_name().and_then(|s| s.to_str())
            }
            #[cfg(test)]
            fn test_only() {
                let _ = std::fs::read("ok");
                let _ = std::process::Command::new("ok");
            }
        "#;
        assert!(find_forbidden_std_io_in_source(clean)?.is_empty());
        Ok(())
    }
}
