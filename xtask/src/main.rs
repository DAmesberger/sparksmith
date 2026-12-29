mod affected;
mod bench_route;
mod brand_crates;
mod clean_room;
mod connectivity;
mod copper_source;
mod core_modules;
mod f64_lengths;
mod feature_audit;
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

use std::collections::BTreeMap;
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
        && command == "feature-audit"
    {
        return feature_audit::run(rest);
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
    if let Some((command, rest)) = args.split_first()
        && command == "plugin-bench"
    {
        let mut call = vec![
            "run",
            "--locked",
            "--profile",
            "ci",
            "-p",
            "sparksmith-plugin-bench",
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
            run_static_gates()?;
            run_clippy_and_bins()?;
            run_ci_tests(command == "ci")
        }
        "static-gates" => run_static_gates(),
        "ci-tests" => run_ci_tests(true),
        "ci-tests-native" => run_ci_tests(false),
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
            "usage: cargo xtask agent-bench ARGS | route-grade <board.sparksmith|board.kicad_pcb> [--out-dir DIR] [--json PATH] [--reroute] [--save-import PATH] [--save-rerouted PATH] [--profile ID] [--strict-exit] | route-dataset [--boards N] [--out PATH] [--seed S] [--threads T] [--real-board PATH]... | route-bench [--boards N] [--models-dir DIR] [--seed S] [--real-board PATH]... | package [--out DIR] [--release] | release-version TAG [PUBLISHED_TAG]... | update-signing | windows-check [-p PACKAGE]... | ci | ci-native | static-gates | ci-tests | ci-tests-native | fast [--base REV] | affected [--base REV] [--run] | board-parity | wasm | wasm-footprint | layers | core-modules | connectivity | copper-source | f64-lengths \
             | licences --check | brand-crates | clean-room | no-builtin-data | generic-terms | ui-containers | ui-forms | raw-keys | test-frames | generators build [--ship] | check | reproduce | measure \
             | surface --check | --update | workflows --check | --update [--reviewed ID,…] | help --check | --update | --stamp <topic-id> | --site <out> | kicad-compare [--design PATH] | record-website [--shot <slug|view-toggle|all>] [--out <dir>] [--contact-sheet-only] [--list]"
                .into(),
        ),
    }
}

type StaticGate = (&'static str, fn() -> Result<()>);

fn collect_gate_failures(checks: &[StaticGate]) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, check) in checks {
        if let Err(err) = check() {
            eprintln!("static-gates: FAIL {name}: {err}");
            failures.push(format!("{name}: {err}"));
        } else {
            eprintln!("static-gates: ok   {name}");
        }
    }
    failures
}

/// Run every fast static gate (no workspace test compilation), collecting all
/// failures instead of short-circuiting on the first error.
fn run_static_gates() -> Result<()> {
    let checks: &[StaticGate] = &[
        ("layers", layers::check),
        ("core-modules", core_modules::check),
        ("connectivity", connectivity::check),
        ("route-space", route_space::check),
        ("copper-source", copper_source::check),
        ("f64-lengths", f64_lengths::check),
        ("feature-audit", feature_audit::check),
        ("licences", licences::check),
        ("brand-crates", brand_crates::check),
        ("clean-room", clean_room::check),
        ("no-builtin-data", no_builtin_data::check),
        ("generic-terms", generic_terms::check),
        ("ui-containers", ui_containers::check),
        ("ui-forms", ui_forms::check),
        ("raw-keys", raw_keys::check),
        ("test-frames", test_frames::check),
        ("help-offline", help::check_offline),
    ];
    let failures = collect_gate_failures(checks);
    if failures.is_empty() {
        eprintln!("static-gates: all {} gate(s) passed", checks.len());
        Ok(())
    } else {
        Err(format!(
            "static-gates: {} of {} gate(s) failed:\n  - {}",
            failures.len(),
            checks.len(),
            failures.join("\n  - ")
        )
        .into())
    }
}

fn run_clippy_and_bins() -> Result<()> {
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
        "check",
        "--locked",
        "-p",
        "sparksmith",
        "-p",
        "sparksmith-cli",
        "--bins",
        "--profile",
        "ci",
    ])
}

fn record_ci_test_failure(failures: &mut Vec<String>, label: &str, result: Result<()>) {
    if let Err(err) = result {
        eprintln!("ci-tests: FAIL {label}: {err}");
        failures.push(format!("{label}: {err}"));
    } else {
        eprintln!("ci-tests: ok   {label}");
    }
}

/// Run workspace tests, lock/help-registry checks, board parity, and (when
/// `include_wasm` is true) WASM compilation and generator verification.
/// Collects all failures so one CI run reports every broken check.
fn run_ci_tests(include_wasm: bool) -> Result<()> {
    let mut failures = Vec::new();
    // Every test binary runs, so one CI run reports all failures.
    record_ci_test_failure(&mut failures, "workspace-tests", run_workspace_tests());
    // Reuse the unified `--workspace --profile ci` test binaries (zero
    // recompilation) to explicitly assert the lock and help-registry
    // checks ran and passed, and to execute the ignored board-parity test.
    match WorkspaceTestBins::load() {
        Ok(bins) => {
            record_ci_test_failure(
                &mut failures,
                "surface --check",
                bins.run_exact(
                    "sparksmith-automation",
                    TargetKind::Lib,
                    "sparksmith-automation",
                    "session::surface::tests::the_lock_holds",
                    &["SPARKSMITH_SURFACE_UPDATE"],
                    "surface --check",
                ),
            );
            record_ci_test_failure(
                &mut failures,
                "workflows --check",
                bins.run_exact(
                    "sparksmith-automation",
                    TargetKind::Lib,
                    "sparksmith-automation",
                    "workflow::lock::tests::the_lock_holds",
                    &["SPARKSMITH_WORKFLOWS_UPDATE"],
                    "workflows --check",
                ),
            );
            record_ci_test_failure(
                &mut failures,
                "help commands registry",
                bins.run_exact(
                    "sparksmith",
                    TargetKind::Bin,
                    "sparksmith-desktop",
                    help::COMMANDS_REGISTRY_TEST,
                    &["SPARKSMITH_UPDATE_HELP"],
                    "help commands registry",
                ),
            );
            record_ci_test_failure(
                &mut failures,
                "help entries registry",
                bins.run_exact(
                    "sparksmith-automation",
                    TargetKind::Lib,
                    "sparksmith-automation",
                    help::ENTRIES_REGISTRY_TEST,
                    &["SPARKSMITH_UPDATE_HELP"],
                    "help entries registry",
                ),
            );
            record_ci_test_failure(&mut failures, "board-parity", board_parity_with_bins(&bins));
            if include_wasm {
                record_ci_test_failure(&mut failures, "wasm", wasm());
                record_ci_test_failure(
                    &mut failures,
                    "generators",
                    generators::check_with_bins(&bins),
                );
            }
        }
        Err(err) => {
            record_ci_test_failure(&mut failures, "workspace-test-bins", Err(err));
            if include_wasm {
                record_ci_test_failure(&mut failures, "wasm", wasm());
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "ci-tests: {} check(s) failed:\n  - {}",
            failures.len(),
            failures.join("\n  - ")
        )
        .into())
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

/// Whether `cargo-nextest` is available on `PATH`.
fn has_nextest() -> bool {
    Command::new("cargo-nextest")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Run the full workspace test suite in the `ci` profile. Uses `cargo-nextest`
/// when available on `PATH` (followed by doctests) so all test binaries execute
/// concurrently across CPU cores; otherwise falls back to `cargo test`.
fn run_workspace_tests() -> Result<()> {
    if has_nextest() {
        cargo(&[
            "nextest",
            "run",
            "--locked",
            "--workspace",
            "--cargo-profile",
            "ci",
            "--no-fail-fast",
            "--retries",
            "0",
            "--status-level",
            "fail",
            "--final-status-level",
            "slow",
        ])?;
        cargo(&[
            "test",
            "--locked",
            "--workspace",
            "--profile",
            "ci",
            "--doc",
        ])
    } else {
        cargo(&[
            "test",
            "--locked",
            "--workspace",
            "--profile",
            "ci",
            "--no-fail-fast",
        ])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetKind {
    Lib,
    Bin,
    Test,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CompiledTestBin {
    executable: PathBuf,
    manifest_dir: PathBuf,
}

/// Test binaries already compiled by `cargo test --locked --workspace --profile ci`.
/// Reusing them avoids recompiling core/automation/app crates under distinct
/// per-package feature sets during `cargo xtask ci`.
pub(crate) struct WorkspaceTestBins {
    bins: BTreeMap<(String, TargetKind, String), CompiledTestBin>,
}

impl WorkspaceTestBins {
    fn load() -> Result<Self> {
        let cargo_bin = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let workspace_root = root()?;
        let meta_out = Command::new(&cargo_bin)
            .args(["metadata", "--locked", "--no-deps", "--format-version", "1"])
            .current_dir(&workspace_root)
            .output()?;
        if !meta_out.status.success() {
            return Err(format!(
                "cargo metadata failed: {}",
                String::from_utf8_lossy(&meta_out.stderr)
            )
            .into());
        }
        let metadata: serde_json::Value = serde_json::from_slice(&meta_out.stdout)?;
        let packages = Self::package_index(&metadata)?;
        let build_out = Command::new(&cargo_bin)
            .args([
                "test",
                "--locked",
                "--workspace",
                "--profile",
                "ci",
                "--no-run",
                "--message-format=json",
            ])
            .current_dir(&workspace_root)
            .output()?;
        if !build_out.status.success() {
            return Err(format!(
                "cargo test --no-run failed: {}",
                String::from_utf8_lossy(&build_out.stderr)
            )
            .into());
        }
        let stdout = String::from_utf8(build_out.stdout)?;
        Ok(Self {
            bins: Self::parse_artifacts(&stdout, &packages),
        })
    }

    fn package_index(metadata: &serde_json::Value) -> Result<BTreeMap<String, (String, PathBuf)>> {
        let mut index = BTreeMap::new();
        let packages = metadata
            .get("packages")
            .and_then(serde_json::Value::as_array)
            .ok_or("metadata has no packages")?;
        for pkg in packages {
            let Some(id) = pkg.get("id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(name) = pkg.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(manifest) = pkg.get("manifest_path").and_then(serde_json::Value::as_str)
            else {
                continue;
            };
            let Some(dir) = Path::new(manifest).parent() else {
                continue;
            };
            index.insert(id.to_owned(), (name.to_owned(), dir.to_path_buf()));
        }
        Ok(index)
    }

    fn parse_artifacts(
        stdout: &str,
        packages: &BTreeMap<String, (String, PathBuf)>,
    ) -> BTreeMap<(String, TargetKind, String), CompiledTestBin> {
        let mut bins = BTreeMap::new();
        for line in stdout.lines() {
            let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            if msg.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
                continue;
            }
            if msg
                .get("profile")
                .and_then(|p| p.get("test"))
                .and_then(serde_json::Value::as_bool)
                != Some(true)
            {
                continue;
            }
            let Some(executable) = msg.get("executable").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(pkg_id) = msg.get("package_id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some((pkg_name, manifest_dir)) = packages.get(pkg_id) else {
                continue;
            };
            let Some(target) = msg.get("target") else {
                continue;
            };
            let Some(target_name) = target.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(kinds) = target.get("kind").and_then(serde_json::Value::as_array) else {
                continue;
            };
            let (kind, key_name) = if kinds
                .iter()
                .any(|k| matches!(k.as_str(), Some("lib" | "rlib")))
            {
                // Cargo reports lib target names with underscores (crate name),
                // while callers address packages by Cargo.toml package name.
                // Every package has at most one lib target.
                (TargetKind::Lib, pkg_name.clone())
            } else if kinds.iter().any(|k| k.as_str() == Some("bin")) {
                (TargetKind::Bin, target_name.to_owned())
            } else if kinds.iter().any(|k| k.as_str() == Some("test")) {
                (TargetKind::Test, target_name.to_owned())
            } else {
                continue;
            };
            bins.insert(
                (pkg_name.clone(), kind, key_name),
                CompiledTestBin {
                    executable: PathBuf::from(executable),
                    manifest_dir: manifest_dir.clone(),
                },
            );
        }
        bins
    }

    pub(crate) fn run_exact(
        &self,
        package: &str,
        kind: TargetKind,
        target: &str,
        test_name: &str,
        env_remove: &[&str],
        label: &str,
    ) -> Result<()> {
        self.run_binary(
            package,
            kind,
            target,
            &[
                test_name, "--exact", "--format", "pretty", "--color", "never",
            ],
            &[],
            env_remove,
            label,
            1,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_binary(
        &self,
        package: &str,
        kind: TargetKind,
        target: &str,
        args: &[&str],
        envs: &[(&str, &str)],
        env_remove: &[&str],
        label: &str,
        min_passed: usize,
    ) -> Result<()> {
        let bin = self
            .bins
            .get(&(package.to_owned(), kind, target.to_owned()))
            .ok_or_else(|| {
                format!(
                    "{label}: no compiled workspace test binary for {package} ({kind:?} {target})"
                )
            })?;
        eprintln!("{} {}", bin.executable.display(), args.join(" "));
        let mut command = Command::new(&bin.executable);
        command
            .args(args)
            .current_dir(&bin.manifest_dir)
            .env("CARGO_MANIFEST_DIR", &bin.manifest_dir);
        for key in env_remove {
            command.env_remove(key);
        }
        for (key, value) in envs {
            command.env(key, value);
        }
        run_test_requiring_passed(&mut command, label, min_passed)
    }
}

fn board_parity_with_bins(bins: &WorkspaceTestBins) -> Result<()> {
    copper_source::check()?;
    bins.run_binary(
        "sparksmith-automation",
        TargetKind::Test,
        "board_parity",
        &["--include-ignored", "--nocapture"],
        &[],
        &[],
        "board-parity",
        1,
    )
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

    #[test]
    fn parse_artifacts_indexes_lib_bin_and_integration_test_binaries() {
        use super::{TargetKind, WorkspaceTestBins};
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        let mut packages = BTreeMap::new();
        packages.insert(
            "auto-id".to_owned(),
            (
                "sparksmith-automation".to_owned(),
                PathBuf::from("/w/crates/automation"),
            ),
        );
        packages.insert(
            "gen-id".to_owned(),
            (
                "sparksmith-gen-chip".to_owned(),
                PathBuf::from("/w/generators/chip"),
            ),
        );
        packages.insert(
            "app-id".to_owned(),
            ("sparksmith".to_owned(), PathBuf::from("/w/apps/sparksmith")),
        );
        let lines = [
            r#"{"reason":"compiler-artifact","package_id":"auto-id","target":{"kind":["lib"],"name":"sparksmith_automation"},"profile":{"test":true},"executable":"/t/auto-lib"}"#,
            r#"{"reason":"compiler-artifact","package_id":"auto-id","target":{"kind":["test"],"name":"board_parity"},"profile":{"test":true},"executable":"/t/board_parity"}"#,
            r#"{"reason":"compiler-artifact","package_id":"gen-id","target":{"kind":["cdylib","rlib"],"name":"sparksmith_gen_chip"},"profile":{"test":true},"executable":"/t/chip-lib"}"#,
            r#"{"reason":"compiler-artifact","package_id":"app-id","target":{"kind":["bin"],"name":"sparksmith-desktop"},"profile":{"test":true},"executable":"/t/desktop-bin"}"#,
            r#"{"reason":"compiler-artifact","package_id":"app-id","target":{"kind":["bin"],"name":"sparksmith-desktop"},"profile":{"test":false},"executable":"/t/non-test"}"#,
        ]
        .join("\n");
        let parsed = WorkspaceTestBins::parse_artifacts(&lines, &packages);
        assert_eq!(parsed.len(), 4);
        assert_eq!(
            parsed
                .get(&(
                    "sparksmith-automation".into(),
                    TargetKind::Lib,
                    "sparksmith-automation".into()
                ))
                .map(|b| b.executable.as_path()),
            Some(std::path::Path::new("/t/auto-lib"))
        );
        assert_eq!(
            parsed
                .get(&(
                    "sparksmith-automation".into(),
                    TargetKind::Test,
                    "board_parity".into()
                ))
                .map(|b| b.executable.as_path()),
            Some(std::path::Path::new("/t/board_parity"))
        );
        assert_eq!(
            parsed
                .get(&(
                    "sparksmith-gen-chip".into(),
                    TargetKind::Lib,
                    "sparksmith-gen-chip".into()
                ))
                .map(|b| b.executable.as_path()),
            Some(std::path::Path::new("/t/chip-lib"))
        );
        assert_eq!(
            parsed
                .get(&(
                    "sparksmith".into(),
                    TargetKind::Bin,
                    "sparksmith-desktop".into()
                ))
                .map(|b| b.executable.as_path()),
            Some(std::path::Path::new("/t/desktop-bin"))
        );
    }

    #[test]
    fn collect_gate_failures_runs_every_gate_without_short_circuiting() {
        fn ok_gate() -> super::Result<()> {
            Ok(())
        }
        fn fail_first() -> super::Result<()> {
            Err("first boom".into())
        }
        fn fail_second() -> super::Result<()> {
            Err("second boom".into())
        }

        let failures = super::collect_gate_failures(&[
            ("first", fail_first),
            ("passing", ok_gate),
            ("second", fail_second),
        ]);
        assert_eq!(
            failures,
            vec![
                "first: first boom".to_owned(),
                "second: second boom".to_owned(),
            ]
        );
    }
}
