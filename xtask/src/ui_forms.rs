//! Feature panels build forms through the shared card kit
//! (`apps/sparksmith/src/kit`), not raw egui widgets, so every panel has the
//! same label column, controls, sections and messages as Solidcraft's
//! dialogs. Shell, kit, platform-dialog and renderer modules are the
//! infrastructure that may use egui directly; every other module of the
//! desktop app is feature content and is checked. Rust is parsed; code
//! inside macro invocations is not.
//!
//! Feature modules also show error and warning text only through
//! shared field errors, warning rows and refusals (docs/sidebar-ia.md).
use crate::{Result, root};
use std::path::Path;
use syn::visit::{self, Visit};

/// Desktop modules allowed to use egui widgets directly, relative to
/// `apps/sparksmith/src`.
const INFRASTRUCTURE: &[&str] = &[
    "kit",
    "app",
    "app.rs",
    "shell.rs",
    "file_ui.rs",
    "viewport.rs",
    "scene.rs",
    "palette.rs",
    "main.rs",
];

/// Widget types with a kit equivalent.
const TYPES: &[&str] = &[
    "ComboBox",
    "DragValue",
    "CollapsingHeader",
    "Checkbox",
    "Slider",
];

/// `Ui` methods with a kit equivalent: sections, check rows, status lines,
/// text rows and rules.
const METHODS: &[&str] = &[
    "collapsing",
    "checkbox",
    "separator",
    "colored_label",
    "text_edit_singleline",
    "text_edit_multiline",
    "strong",
    "weak",
    "heading",
    "radio_value",
];

const PROBLEM_TONES: &[&str] = &["Error", "Warning"];

#[derive(Default)]
struct Guard {
    found: Vec<String>,
    /// Lines of `Tone::Error` and `Tone::Warning` paths.
    problems: Vec<usize>,
    /// Local aliases imported for `egui` (e.g. `use eframe::egui as ui_lib`).
    egui_aliases: std::collections::BTreeSet<String>,
}

impl Guard {
    fn visit_use_tree(
        &mut self,
        tree: &syn::UseTree,
        under_egui: bool,
        under_eframe: bool,
        glob_module: bool,
    ) {
        match tree {
            syn::UseTree::Path(path) => {
                let ident = path.ident.to_string();
                let is_egui_root = ident == "egui" || self.egui_aliases.contains(&ident);
                let next_egui = under_egui || is_egui_root;
                let next_eframe = under_eframe || ident == "eframe";
                // Only module-level globs (e.g. `egui::*`, `egui::widgets::*`)
                // can import widget types; enum-variant globs like `egui::Key::*`
                // start with an uppercase type name and cannot.
                let next_glob = if is_egui_root {
                    true
                } else if under_egui {
                    glob_module && ident.chars().next().is_some_and(char::is_lowercase)
                } else {
                    false
                };
                if next_egui && TYPES.contains(&ident.as_str()) {
                    let line = path.ident.span().start().line;
                    self.found.push(format!("line {line}: use egui::{ident}"));
                }
                self.visit_use_tree(&path.tree, next_egui, next_eframe, next_glob);
            }
            syn::UseTree::Name(name) => {
                let ident = name.ident.to_string();
                if under_egui && TYPES.contains(&ident.as_str()) {
                    let line = name.ident.span().start().line;
                    self.found.push(format!("line {line}: use egui::{ident}"));
                }
            }
            syn::UseTree::Rename(rename) => {
                let ident = rename.ident.to_string();
                let alias = rename.rename.to_string();
                if ident == "egui" && (under_eframe || !under_egui) {
                    self.egui_aliases.insert(alias);
                } else if under_egui && TYPES.contains(&ident.as_str()) {
                    let line = rename.ident.span().start().line;
                    self.found.push(format!("line {line}: use egui::{ident}"));
                }
            }
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.visit_use_tree(item, under_egui, under_eframe, glob_module);
                }
            }
            syn::UseTree::Glob(glob) => {
                if under_egui && glob_module {
                    let line = syn::spanned::Spanned::span(glob).start().line;
                    self.found.push(format!("line {line}: use egui::*"));
                }
            }
        }
    }
}

impl<'ast> Visit<'ast> for Guard {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.visit_use_tree(&item.tree, false, false, false);
        visit::visit_item_use(self, item);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let egui_tail = match names.as_slice() {
            [first, rest @ ..] if first == "egui" || self.egui_aliases.contains(first) => {
                Some(rest)
            }
            [first, second, rest @ ..] if first == "eframe" && second == "egui" => Some(rest),
            _ => None,
        };
        if let Some(tail) = egui_tail
            && let Some(name) = tail.iter().find(|n| TYPES.contains(&n.as_str()))
        {
            let line = syn::spanned::Spanned::span(path).start().line;
            self.found.push(format!("line {line}: egui::{name}"));
        }
        if let [.., tone, level] = names.as_slice()
            && tone == "Tone"
            && PROBLEM_TONES.contains(&level.as_str())
        {
            self.problems
                .push(syn::spanned::Spanned::span(path).start().line);
        }
        visit::visit_path(self, path);
    }
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        let name = call.method.to_string();
        if METHODS.contains(&name.as_str()) {
            let line = call.method.span().start().line;
            self.found.push(format!("line {line}: .{name}(…)"));
        }
        visit::visit_expr_method_call(self, call);
    }
}

fn feature_files(directory: &Path, base: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        let relative = path.strip_prefix(base).unwrap_or(&path);
        let first = relative
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .unwrap_or_default();
        if INFRASTRUCTURE.contains(&first.as_str()) {
            continue;
        }
        if path.is_dir() {
            feature_files(&path, base, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
fn scan(source: &str) -> std::result::Result<Vec<String>, syn::Error> {
    Ok(guard(source)?.found)
}

fn guard(source: &str) -> std::result::Result<Guard, syn::Error> {
    let syntax = syn::parse_file(source)?;
    let mut guard = Guard::default();
    guard.visit_file(&syntax);
    Ok(guard)
}

/// Report all raw problem-tone sites in a feature module.
fn message_violation(file: &str, lines: &[usize]) -> Option<String> {
    (!lines.is_empty()).then(|| {
        let at: Vec<String> = lines.iter().map(usize::to_string).collect();
        format!(
            "{file}: {} error or warning messages (lines {}), none allowed; use kit::field_error, kit::warning_row or kit::refusal",
            lines.len(),
            at.join(", ")
        )
    })
}

pub fn check() -> Result<()> {
    let base = root()?.join("apps/sparksmith/src");
    let mut files = Vec::new();
    feature_files(&base, &base, &mut files)?;
    let mut violations = Vec::new();
    for file in &files {
        let source = std::fs::read_to_string(file)?;
        let found = guard(&source).map_err(|e| format!("{}: cannot parse: {e}", file.display()))?;
        violations.extend(
            found
                .found
                .into_iter()
                .map(|f| format!("{}: {f}; build forms with crate::kit", file.display())),
        );
        let relative = file
            .strip_prefix(&base)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");
        violations.extend(message_violation(&relative, &found.problems));
    }
    if violations.is_empty() {
        eprintln!(
            "UI forms: {} feature modules use the card kit for controls and diagnostics",
            files.len()
        );
        Ok(())
    } else {
        Err(violations.join("\n").into())
    }
}

#[cfg(test)]
mod tests {
    use super::scan;

    #[test]
    fn raw_form_widgets_are_rejected_and_kit_calls_are_allowed() -> Result<(), syn::Error> {
        assert_eq!(
            scan("fn f(ui: &mut egui::Ui){ egui::ComboBox::from_id_salt(1); }")?.len(),
            1
        );
        assert_eq!(
            scan("fn f(ui: &mut egui::Ui){ ui.collapsing(\"x\", |_| {}); }")?.len(),
            1
        );
        assert_eq!(
            scan("fn f(ui: &mut egui::Ui){ ui.checkbox(&mut b, \"x\"); }")?.len(),
            1
        );
        assert_eq!(
            scan(
                "fn f(ui: &mut egui::Ui){ kit::check_row(ui, \"x\", &mut b); kit::section(ui, 1, \"T\", true, None, |_| {}); }"
            )?,
            Vec::<String>::new()
        );
        Ok(())
    }

    #[test]
    fn every_feature_module_uses_the_shared_problem_rows() -> crate::Result<()> {
        let base = crate::root()?.join("apps/sparksmith/src");
        let mut files = Vec::new();
        super::feature_files(&base, &base, &mut files)?;
        for file in files {
            let parsed = super::guard(&std::fs::read_to_string(&file)?)?;
            assert!(
                parsed.problems.is_empty(),
                "{} still has raw problem messages at {:?}",
                file.display(),
                parsed.problems
            );
        }
        Ok(())
    }

    #[test]
    fn raw_errors_and_warnings_are_rejected_at_every_site() -> Result<(), syn::Error> {
        let source = "fn f(ui: &mut egui::Ui){ kit::status(ui, \"x\", kit::Tone::Error); kit::status(ui, \"y\", Tone::Warning); kit::status(ui, \"z\", Tone::Dim); }";
        let found = super::guard(source)?;
        assert_eq!(found.problems, vec![1, 1]);
        assert!(super::message_violation("a.rs", &[]).is_none());
        let over = super::message_violation("a.rs", &found.problems);
        assert!(over.is_some_and(|m| m.contains("kit::field_error")));
        let kit = super::guard(
            "fn f(ui: &mut egui::Ui){ kit::field_error(ui, &r, \"m\", true); kit::refusal(ui, \"m\"); }",
        )?;
        assert!(kit.problems.is_empty());
        Ok(())
    }

    #[test]
    fn imported_and_eframe_qualified_widgets_are_rejected() -> Result<(), syn::Error> {
        assert_eq!(
            scan("use egui::ComboBox; fn f() { ComboBox::from_id_salt(1); }")?.len(),
            1
        );
        assert_eq!(
            scan("use eframe::egui::{DragValue, Slider as S};")?.len(),
            2
        );
        assert_eq!(
            scan("fn f() { eframe::egui::Checkbox::new(&mut b, \"x\"); }")?.len(),
            1
        );
        assert_eq!(
            scan("use eframe::egui as ui_lib; fn f() { ui_lib::CollapsingHeader::new(\"x\"); }")?
                .len(),
            1
        );
        assert_eq!(scan("use egui::*;")?.len(), 1);
        assert!(scan("use egui::{Color32, Pos2, Vec2};")?.is_empty());
        Ok(())
    }
}
