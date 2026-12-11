mod affected;
mod bench_route;
mod brand_crates;
mod clean_room;
mod connectivity;
mod copper_source;
mod core_modules;
mod f64_lengths;
mod generators;
mod generic_terms;
mod help;
mod kicad_compare;
mod layers;
mod licences;
mod no_builtin_data;
mod package;
mod raw_keys;
mod record_website;
mod release;
mod route_grade;
mod route_space;
mod test_frames;
mod ui_containers;
mod ui_forms;
mod windows_check;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub(crate) type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> ExitCode {
    if std::env::var_os(generators::WRAP_ENV).is_some() {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        return generators::wrap_rustc(&args).unwrap_or_else(|error| {
            eprintln!("xtask rustc wrapper: {error}");
            ExitCode::FAILURE
        });
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

pub(crate) fn root() -> Result<PathBuf> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "cannot find workspace root".into())
}

/// The folder Cargo builds into, as it says itself.
pub(crate) fn cargo_metadata_target() -> Result<PathBuf> {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
        .current_dir(root()?)
        .output()?;
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    metadata["target_directory"]
        .as_str()
        .map(PathBuf::from)
        .ok_or_else(|| "cargo names no target directory".into())
}

fn cargo(args: &[&str]) -> Result<()> {
    eprintln!("cargo {}", args.join(" "));
    let status = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(args)
        .current_dir(root()?)
        .status()?;
    if !status.success() {
        return Err(format!("cargo {} failed: {status}", args.join(" ")).into());
    }
    Ok(())
}

fn run() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    if let Some((command, rest)) = args.split_first()
        && command == "generators"
    {
        return generators::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "surface"
    {
        return surface(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "workflows"
    {
        return workflows(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "fast"
    {
        return affected::run_fast(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "affected"
    {
        return affected::run_affected(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "kicad-compare"
    {
        return kicad_compare::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "help"
    {
        return help::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "windows-check"
    {
        return windows_check::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "package"
    {
        return package::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "record-website"
    {
        return record_website::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "release-version"
    {
        return release::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "update-signing"
    {
        return release::update_signing(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "route-dataset"
    {
        return bench_route::run_dataset(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "route-bench"
    {
        return bench_route::run_bench(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "route-grade"
    {
        return route_grade::run(rest);
    }
    if let Some((command, rest)) = args.split_first()
        && command == "agent-bench"
    {
        let mut call = vec![
            "run",
            "--locked",
            "--profile",
            "ci",
            "-p",
            "sparksmith-agent-bench",
            "--",
        ];
        call.extend(rest.iter().map(String::as_str));
        return cargo(&call);
    }
    let command = match args.as_slice() {
        [command] => command.as_str(),
        [command, flag] if command == "licences" && flag == "--check" => "licences --check",
        _ => "help",
    };
    match command {
        "ci" | "ci-native" => {
            cargo(&["fmt", "--all", "--", "--check"])?;
            layers::check()?;
            core_modules::check()?;
            connectivity::check()?;
            route_space::check()?;
            copper_source::check()?;
            f64_lengths::check()?;
            surface(&["--check".into()])?;
            workflows(&["--check".into()])?;
            help::run(&["--check".into()])?;
            licences::check()?;
            brand_crates::check()?;
            clean_room::check()?;
            no_builtin_data::check()?;
            generic_terms::check()?;
            ui_containers::check()?;
            ui_forms::check()?;
            raw_keys::check()?;
            test_frames::check()?;
            cargo(&[
                "clippy",
                "--locked",
                "--workspace",
                "--all-targets",
                "--profile",
                "ci",
                "--",
                "-D",
                "warnings",
            ])?;
            // The shipped binaries alone, without dev-dependencies: test
            // fixtures (`sparksmith-core/test-fixtures`) never build into them.
            cargo(&[
                "check", "--locked", "-p", "sparksmith", "-p", "sparksmith-cli", "--bins", "--profile",
                "ci",
            ])?;
            // Every test binary runs, so one CI run reports all failures.
            cargo(&[
                "test",
                "--locked",
                "--workspace",
                "--profile",
                "ci",
                "--no-fail-fast",
            ])?;
            board_parity()?;
            if command == "ci" {
                wasm()?;
                generators::run(&["check".into()])?;
            }
            Ok(())
        }
        "board-parity" => board_parity(),
        "wasm" => wasm(),
        "wasm-footprint" => wasm_tests("sparksmith-solidcraft", "footprint::tests", "footprint"),
        "layers" => layers::check(),
        "core-modules" => core_modules::check(),
        "connectivity" => connectivity::check(),
        "route-space" => route_space::check(),
        "copper-source" => copper_source::check(),
        "f64-lengths" => f64_lengths::check(),
        "clean-room" => clean_room::check(),
        "no-builtin-data" | "no-builtin-parts" => no_builtin_data::check(),
        "generic-terms" => generic_terms::check(),
        "licences --check" => licences::check(),
        "brand-crates" => brand_crates::check(),
        "ui-containers" => ui_containers::check(),
        "ui-forms" => ui_forms::check(),
        "raw-keys" => raw_keys::check(),
        "test-frames" => test_frames::check(),
        _ => Err(
            "usage: cargo xtask agent-bench ARGS | route-grade <board.sparksmith|board.kicad_pcb> [--out-dir DIR] [--json PATH] [--reroute] [--save-import PATH] [--save-rerouted PATH] [--profile ID] [--strict-exit] | route-dataset [--boards N] [--out PATH] [--seed S] [--threads T] [--real-board PATH]... | route-bench [--boards N] [--models-dir DIR] [--seed S] [--real-board PATH]... | package [--out DIR] [--release] | release-version TAG [PUBLISHED_TAG]... | update-signing | windows-check [-p PACKAGE]... | ci | ci-native | fast [--base REV] | affected [--base REV] [--run] | board-parity | wasm | wasm-footprint | layers | core-modules | connectivity | copper-source | f64-lengths \
             | licences --check | brand-crates | clean-room | no-builtin-data | generic-terms | ui-containers | ui-forms | raw-keys | test-frames | generators build [--ship] | check | reproduce | measure \
             | surface --check | --update | workflows --check | --update [--reviewed ID,…] | help --check | --update | --stamp <topic-id> | --site <out> | kicad-compare [--design PATH] | record-website [--shot <slug|view-toggle|all>] [--out <dir>] [--contact-sheet-only] [--list]"
                .into(),
        ),
    }
}

/// `cargo xtask surface --check | --update`: the catalog against the
/// committed `crates/automation/surface.lock` (per module its version and
/// digest, per entry its class and parameter and reply digests) and
/// `surface.schemas` (each entry's parameter and reply schemas and the types it
/// reaches, compared structurally). A change without the version it
/// needs fails; `--update` records the lock once the versions are right. The catalog is built from the automation crate's types, so
/// the check is that crate's test `session::surface::tests::the_lock_holds`.
fn count_passed_tests(output: &str) -> usize {
    output
        .lines()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("test result: ok.")?;
            let count = rest.split_whitespace().next()?;
            let after = rest.trim_start().strip_prefix(count)?.trim_start();
            after
                .starts_with("passed;")
                .then(|| count.parse::<usize>().ok())
                .flatten()
        })
        .sum()
}

fn run_test_requiring_passed(command: &mut Command, label: &str, min_passed: usize) -> Result<()> {
    use std::io::Write;
    let output = command.output()?;
    let _ = std::io::stdout().write_all(&output.stdout);
    let _ = std::io::stderr().write_all(&output.stderr);
    if !output.status.success() {
        return Err(format!("{label} failed: {}", output.status).into());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let passed = count_passed_tests(&stdout) + count_passed_tests(&stderr);
    if passed < min_passed {
        return Err(format!(
            "{label}: expected at least {min_passed} passed test(s), but {passed} ran \
             (filter mismatch or ignored test)"
        )
        .into());
    }
    Ok(())
}

fn surface(args: &[String]) -> Result<()> {
    let update = match args {
        [flag] if flag == "--check" => false,
        [flag] if flag == "--update" => true,
        _ => return Err("usage: cargo xtask surface --check | --update".into()),
    };
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .args([
            "test",
            "--locked",
            "--profile",
            "ci",
            "-p",
            "sparksmith-automation",
            "--lib",
            "session::surface::tests::the_lock_holds",
            "--",
            "--exact",
        ])
        .current_dir(root()?);
    if update {
        command.env("SPARKSMITH_SURFACE_UPDATE", "1");
    }
    run_test_requiring_passed(&mut command, &format!("surface {}", args.join(" ")), 1)
}

/// `cargo xtask workflows --check | --update`: every shipped workflow and
/// plugin bundle against the committed `library/assist/workflows/versions.lock`
/// (its version, the digest of every file in its folder, and the surface
/// entries it calls with their schema and reply digests). A bundle whose
/// files changed without a newer version fails, and so does one calling an
/// entry that changed while its `needs` lags the entry's module;
/// `--update` records the lock once both hold, `--reviewed ID,…` recording
/// that those bundles do not use what changed. The check is the automation crate's test
/// `workflow::lock::tests::the_lock_holds`.
fn workflows(args: &[String]) -> Result<()> {
    let (update, reviewed) = match args {
        [flag] if flag == "--check" => (false, None),
        [flag] if flag == "--update" => (true, None),
        [flag, reviewed, ids] if flag == "--update" && reviewed == "--reviewed" => {
            (true, Some(ids.clone()))
        }
        _ => {
            return Err("usage: cargo xtask workflows --check | --update [--reviewed ID,…]".into());
        }
    };
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .args([
            "test",
            "--locked",
            "--profile",
            "ci",
            "-p",
            "sparksmith-automation",
            "--lib",
            "workflow::lock::tests::the_lock_holds",
            "--",
            "--exact",
        ])
        .current_dir(root()?);
    if update {
        command.env("SPARKSMITH_WORKFLOWS_UPDATE", "1");
    }
    if let Some(ids) = reviewed {
        // The bundles whose authors recorded that they do not use what
        // changed in the entries they call.
        command.env("SPARKSMITH_WORKFLOWS_REVIEWED", ids);
    }
    run_test_requiring_passed(&mut command, &format!("workflows {}", args.join(" ")), 1)
}

/// Execute a crate's wasm proof tests in Node, separately from the
/// compile-only gate: the footprint evaluator's golden hashes (`wasm-footprint`, native/wasm
/// agreement). Requires the wasm-bindgen test runner matching Cargo.lock
/// and Node on PATH.
fn wasm_tests(package: &str, filter: &str, what: &str) -> Result<()> {
    let runner = std::env::var_os("CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER")
        .unwrap_or_else(|| "wasm-bindgen-test-runner".into());
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .args([
            "test",
            "--locked",
            "-p",
            package,
            "--lib",
            "--profile",
            "ci",
            "--target",
            "wasm32-unknown-unknown",
            "--target-dir",
            "target/wasm-test",
            filter,
        ])
        .env("CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER", runner)
        .current_dir(root()?);
    run_test_requiring_passed(&mut command, &format!("wasm {what} tests"), 1)
}

/// The board's exact native build against the board plan it is made
/// from, on every example board (`crates/automation/tests/board_parity.rs`):
/// the same flat bodies by kind, source, layer, box and volume, and every
/// native body as recorded in its `tests/board_parity/` record; and the
/// live view's meshes of each plan (`mesh::parity`). The exact build is
/// slow, so the workspace tests leave it out and CI runs it once, here.
fn board_parity() -> Result<()> {
    // Layout draws the plan's copper only, so 2D and 3D agree by
    // construction (and `board_parity`'s copper test measures it).
    copper_source::check()?;
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .args([
            "test",
            "--locked",
            "--profile",
            "ci",
            "-p",
            "sparksmith-automation",
            "--test",
            "board_parity",
            "--",
            "--include-ignored",
            "--nocapture",
        ])
        .current_dir(root()?);
    run_test_requiring_passed(&mut command, "board-parity", 1)
}

/// The pure core and the native adapter must build for the browser.
fn wasm() -> Result<()> {
    cargo(&[
        "check",
        "--locked",
        "-p",
        "sparksmith-core",
        "-p",
        "sparksmith-solidcraft",
        "-p",
        "sparksmith-generators",
        "-p",
        "sparksmith-hub-contract",
        "--lib",
        "--target",
        "wasm32-unknown-unknown",
        "--target-dir",
        "target/wasm-check",
        "--profile",
        "ci",
    ])
}

#[cfg(test)]
mod main_tests {
    use super::count_passed_tests;

    #[test]
    fn count_passed_tests_detects_zero_matches_and_sums_runs() {
        assert_eq!(
            count_passed_tests(
                "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
            ),
            0
        );
        assert_eq!(
            count_passed_tests(
                "running 1 test\ntest a ... ignored\n\ntest result: ok. 0 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n"
            ),
            0
        );
        assert_eq!(
            count_passed_tests(
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 42 filtered out\n\
                 test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n"
            ),
            4
        );
        assert_eq!(
            count_passed_tests("test result: FAILED. 1 passed; 1 failed; 0 ignored\n"),
            0
        );
    }
}
