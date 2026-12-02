//! Every egui frame a test runs goes through one helper per crate
//! (`apps/sparksmith/src/test_frame.rs`, `crates/ui/src/test_frame.rs`),
//! which hands the frame's texture uploads over: an output dropped with
//! them pending fails egui's debug assertion, and each harness that ran
//! frames by hand dropped them once. This check parses the app and the UI
//! crate, test code included, and rejects a direct frame run (`run_ui`,
//! `run_pass`, or `Context::run` by path) outside those two modules,
//! naming the file and line. The app itself never runs a frame: eframe
//! does.
use crate::{Result, root};
use std::path::Path;
use syn::visit::{self, Visit};

/// The methods that run an egui frame.
const RUNS: &[&str] = &["run_ui", "run_pass"];

/// The folders checked and the one helper each may run frames in.
const CHECKED: &[(&str, &str)] = &[
    ("apps/sparksmith/src", "test_frame.rs"),
    ("crates/ui/src", "test_frame.rs"),
];

#[derive(Default)]
struct Finder {
    lines: Vec<usize>,
}

impl<'ast> Visit<'ast> for Finder {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        if RUNS.contains(&call.method.to_string().as_str()) {
            self.lines
                .push(syn::spanned::Spanned::span(&call.method).start().line);
        }
        visit::visit_expr_method_call(self, call);
    }
    fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
        if let syn::Expr::Path(path) = &*call.func {
            let segments: Vec<String> = path
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let last = segments.last().map(String::as_str).unwrap_or_default();
            let on_context = segments.len() >= 2 && segments[segments.len() - 2] == "Context";
            if on_context && (last == "run" || RUNS.contains(&last)) {
                self.lines
                    .push(syn::spanned::Spanned::span(&path.path).start().line);
            }
        }
        visit::visit_expr_call(self, call);
    }
}

/// The direct frame runs of one source file, by line.
fn scan(source: &str) -> std::result::Result<Vec<usize>, String> {
    let syntax = syn::parse_file(source).map_err(|e| e.to_string())?;
    let mut finder = Finder::default();
    finder.visit_file(&syntax);
    Ok(finder.lines)
}

fn rust_files(directory: &Path, out: &mut Vec<std::path::PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

pub fn check() -> Result<()> {
    let mut violations = Vec::new();
    for (folder, helper) in CHECKED {
        let base = root()?.join(folder);
        let mut files = Vec::new();
        rust_files(&base, &mut files)?;
        for file in files {
            let name = file
                .strip_prefix(&base)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            if name == *helper {
                continue;
            }
            let source = std::fs::read_to_string(&file)?;
            let lines = scan(&source).map_err(|e| format!("{folder}/{name}: cannot parse: {e}"))?;
            for line in lines {
                violations.push(format!(
                    "{folder}/{name}:{line}: a frame run by hand; run it with crate::test_frame::run (or run_keeping), which hands its texture uploads over"
                ));
            }
        }
    }
    if violations.is_empty() {
        eprintln!("Test frames passed");
        Ok(())
    } else {
        Err(violations.join("\n").into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_run_by_hand_is_found_in_test_code_too() {
        let found = scan(
            "fn f(ctx: &egui::Context) { let _ = ctx.run_ui(input, |ui| {}); }\n\
             #[cfg(test)] mod tests {\n\
             fn g(ctx: &Context) { ctx.run_pass(input, |c| {}); egui::Context::run(ctx, input, |c| {}); }\n\
             }",
        );
        assert_eq!(found, Ok(vec![1, 3, 3]));
    }

    #[test]
    fn the_helper_and_other_runs_are_not_frames() {
        assert_eq!(
            scan(
                "fn f(ctx: &egui::Context) { crate::test_frame::run(ctx, input, |ui| {}); \
                 screen.run(vec![], |ui| {}); harness.run(); }"
            ),
            Ok(vec![])
        );
    }
}
