//! `cargo xtask route-space`: the topological space model (`layout::route_space`)
//! is a pure, derived planning index (`docs/design/autorouter.md` §4 & §11.2).
//!
//! It must never:
//! - decide connectivity (never reference `connectivity`, `CopperGraph`,
//!   `JOIN_TOLERANCE_MM`, or `JOIN_REACH_MM`);
//! - commit or mutate board copper (never reference `apply_routes`,
//!   `check_committed`, or take `&mut Project`);
//! - call platform-varying transcendental functions (`sin`, `cos`, `tan`,
//!   `asin`, `acos`, `atan`, `atan2`) in non-test decision code.
use crate::{Result, root};
use std::path::{Path, PathBuf};
use syn::visit::{self, Visit};

const FILES: &[&str] = &[
    "crates/editor-core/src/layout/route_space.rs",
    "crates/editor-core/src/layout/route_space/",
    // The learned prior's projection onto portals: derived pricing only, and
    // deterministic algebra (doubled angles from coordinate differences).
    "crates/editor-core/src/layout/autoroute/prior.rs",
];

const FORBIDDEN_IDENTS: &[&str] = &[
    "connectivity",
    "CopperGraph",
    "JOIN_TOLERANCE_MM",
    "JOIN_REACH_MM",
    "apply_routes",
    "check_committed",
];

const FORBIDDEN_TRIG: &[&str] = &["sin", "cos", "tan", "asin", "acos", "atan", "atan2"];

fn test_only(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        a.path().is_ident("cfg")
            && a.parse_args::<syn::Meta>()
                .is_ok_and(|m| m.path().is_ident("test"))
    })
}

fn line(span: proc_macro2::Span) -> usize {
    span.start().line
}

#[derive(Default)]
struct Checker {
    violations: Vec<(usize, String)>,
}

impl<'ast> Visit<'ast> for Checker {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if !test_only(&item.attrs) {
            visit::visit_item_mod(self, item);
        }
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_item_fn(self, item);
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !test_only(&item.attrs) {
            visit::visit_impl_item_fn(self, item);
        }
    }

    fn visit_ident(&mut self, ident: &'ast proc_macro2::Ident) {
        let name = ident.to_string();
        if FORBIDDEN_IDENTS.contains(&name.as_str()) {
            self.violations.push((
                line(ident.span()),
                format!(
                    "references `{name}`; route_space is a pure planning index and makes no connectivity or commit decisions"
                ),
            ));
        }
    }

    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let name = call.method.to_string();
        if FORBIDDEN_TRIG.contains(&name.as_str()) {
            self.violations.push((
                line(call.method.span()),
                format!(
                    "calls `.{name}()` in non-test code; route_space stays algebraic for native/wasm determinism"
                ),
            ));
        }
        visit::visit_expr_method_call(self, call);
    }

    fn visit_type_reference(&mut self, r: &'ast syn::TypeReference) {
        if r.mutability.is_some()
            && let syn::Type::Path(p) = &*r.elem
            && p.path.segments.last().is_some_and(|s| s.ident == "Project")
        {
            self.violations.push((
                line(r.and_token.span),
                "takes `&mut Project`; route_space never mutates the document".into(),
            ));
        }
        visit::visit_type_reference(self, r);
    }
}

fn collect_rs(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        if path.extension().is_some_and(|e| e == "rs") {
            out.push(path.to_path_buf());
        }
        return Ok(());
    }
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            let p = entry?.path();
            collect_rs(&p, out)?;
        }
    }
    Ok(())
}

pub fn check() -> Result<()> {
    let root = root()?;
    let mut files = Vec::new();
    for rel in FILES {
        let full = root.join(rel);
        if full.exists() {
            collect_rs(&full, &mut files)?;
        }
    }
    files.sort();
    if files.is_empty() {
        return Err("route-space: no route_space source files found".into());
    }
    let mut problems = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("tests.rs") || rel.contains("/tests/") {
            continue;
        }
        let source = std::fs::read_to_string(file)?;
        let ast = syn::parse_file(&source).map_err(|e| format!("{rel}: {e}"))?;
        let mut checker = Checker::default();
        checker.visit_file(&ast);
        for (at, msg) in checker.violations {
            problems.push(format!("{rel}:{at}: {msg}"));
        }
    }
    if problems.is_empty() {
        eprintln!(
            "route-space: {} file(s) pass purity, boundary and determinism checks",
            files.len()
        );
        Ok(())
    } else {
        Err(format!("route-space gate failed:\n  {}", problems.join("\n  ")).into())
    }
}
