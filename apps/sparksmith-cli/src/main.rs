//! Command-line access to Sparksmith's command engine (`sparksmith`). Every subcommand is a
//! thin transport over `sparksmith_automation::Session`.
mod assembly;
mod check_bodies;
mod design_body;
mod fab;
mod fab_profile;
mod firmware;
mod interrupt;
mod models;
mod panel;
mod part;
mod pinout;
mod plugin;
mod render;
mod replay;
mod review_diff;
mod run_inspect;
mod script;
mod stackup;
mod sync;
mod workflow_driver;

use serde_json::{Value, json};
use sparksmith_automation::{Caller, Grant, Mode, Session, lines, live, mcp, session};
use sparksmith_core::Engine;
use std::io::{self, Write};
use std::process::ExitCode;

/// Large enough for one batch of draft definition edits.
const MAX_REQUEST: usize = 4 * 1024 * 1024;

const USAGE: &str = concat!(
    "usage: ",
    sparksmith_core::product_short_name!(),
    " <command>
  --version                        print the version
  commands                         print request, document and diagnostic schemas
  stdio [--permission-mode MODE] [--allow-folder DIR]... [--offline] [FILE.sparksmith]
                                   JSON-lines requests on stdin, replies on stdout,
                                   gated exactly as mcp is, because ",
    sparksmith_core::product_name!(),
    " cannot
                                   tell a script from a model
  stdio --operator [--offline] [FILE.sparksmith]
                                   the same, ungated: you are running this yourself,
                                   not a model; every class runs (settings, library
                                   sources, any path), as at the command line
  mcp [--permission-mode MODE] [--allow-folder DIR]... [--offline] [FILE.sparksmith]
      [--no-script] [--wire-log NEW_FILE] [--bench-trace NEW_FILE [--bench-detail line|input|full]]
                                   MCP server on stdio (protocol 2026-07-28), always
                                   gated: the mode (ask-every-time, auto-allow-edits
                                   by default, allow-all) decides what runs, paths are
                                   limited to the given folders and FILE's, what would
                                   need a person is refused (gate.needs_person), and
                                   settings never change; --offline (or SPARKSMITH_OFFLINE=1)
                                   disables Sparksmith Hub online catalog queries;
                                   --no-script omits the script
                                   verb (6-verb control mode); --wire-log records every
                                   line in and out, byte for byte, in a new file
  mcp --live [--port PORT] [--no-script] [--wire-log NEW_FILE]
                                   MCP server for the project open in the ",
    sparksmith_core::product_name!(),
    "
                                   window (Help › Connect AI assistants…): the
                                   window's undo history, its permission choice
                                   and its Allow/Deny; the token comes from the
                                   window's token file or SPARKSMITH_CONTROL_TOKEN
  showcase NEW_FILE.sparksmith [--profile ID]
                                   write the 4-layer PCB showcase project on a profile
                                   from the fab profile library (else the default)
  parts NEW_FILE.sparksmith          write a synthetic catalog of 24 invented EX- parts
  sample-library NEW_DIR [NAME]    write the synthetic catalog as a library folder
  export FILE.sparksmith NEW_FILE.solidcraft|.step|.glb [--tier mechanical|full] [--write-anyway]
                                   export the board as a native Solidcraft model:
                                   laminate, pads and parts (the default), or with
                                   every copper body; its bodies are checked
                                   against the board plan
  export-schematic-pdf FILE.sparksmith OUT.pdf [--sheet ID]...
                                   print the schematic (all sheets, or the given
                                   sheets in page order) as a vector PDF
  check-bodies FILE.sparksmith [--all]
                                   each placed 3D body's lead contacts on the
                                   board against its pads (the board check's
                                   body_off_pads): counts and a histogram, then the
                                   parts with a lead off its pad (--all: every part)"
);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

/// [`USAGE`] with the slice subcommands that are available.
fn usage() -> String {
    [
        pinout::USAGE,
        firmware::USAGE,
        fab_profile::USAGE,
        stackup::USAGE,
        models::USAGE,
        design_body::USAGE,
        fab::USAGE,
        panel::USAGE,
        assembly::USAGE,
        review_diff::USAGE,
        part::USAGE,
        plugin::USAGE,
        workflow_driver::USAGE,
        render::USAGE,
        replay::USAGE,
        run_inspect::USAGE,
        script::USAGE,
        sync::USAGE,
    ]
    .into_iter()
    .filter(|u| !u.is_empty())
    .fold(USAGE.to_owned(), |text, line| format!("{text}\n  {line}"))
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// The context `run` entered for this thread: the shipped standards and
/// materials every engine of this run is handed.
fn context() -> Result<std::sync::Arc<sparksmith_core::library::standards::Context>> {
    Ok(sparksmith_core::library::standards::Context::current()?)
}

fn print(value: &Value) -> Result<()> {
    let mut stdout = io::stdout().lock();
    serde_json::to_writer_pretty(&mut stdout, value)?;
    writeln!(stdout)?;
    Ok(())
}

/// Run one request; a failure becomes the process error.
fn execute(session: &mut Session, request: Value) -> Result<Value> {
    let reply = session.dispatch(request);
    if reply["ok"] == true {
        Ok(reply["result"].clone())
    } else {
        Err(reply["error"].to_string().into())
    }
}

/// Build the online registry source for a headless CLI/MCP session unless
/// disabled via `--offline`, `SPARKSMITH_OFFLINE`, or `settings.registries`
/// with `enabled: false`. Performs zero network I/O on construction; queries
/// degrade cleanly when offline.
fn build_online_source(
    offline: bool,
    env_offline: bool,
    dirs: Option<&sparksmith_io::settings::UserDirs>,
    settings: &sparksmith_io::settings::UserSettings,
) -> Option<std::sync::Arc<dyn sparksmith_automation::session::online::OnlineSource>> {
    if offline || env_offline {
        return None;
    }
    let reg = sparksmith_io::settings::effective_registry_setting(settings);
    if !reg.enabled {
        return None;
    }
    let cache = dirs.map(|d| d.cache.as_path());
    let config = dirs.map(|d| d.config.as_path());
    match sparksmith_assist::registry::RegistryClient::new(&reg.url, cache) {
        Ok(client) => {
            if let Ok(network) = sparksmith_assist::settings::network(config) {
                client.set_network(network);
            }
            Some(std::sync::Arc::new(client)
                as std::sync::Arc<
                    dyn sparksmith_automation::session::online::OnlineSource,
                >)
        }
        Err(error) => {
            eprintln!("online library unavailable: {error}");
            None
        }
    }
}

/// A session over explicit user directories (`dirs`), optional existing default
/// local library (`default_local_dir`), and online catalog toggle.
fn user_session_for(
    mut engine: Engine,
    dirs: Option<sparksmith_io::settings::UserDirs>,
    default_local_dir: Option<&std::path::Path>,
    offline: bool,
    env_offline: bool,
) -> Session {
    let sources = match &dirs {
        Some(dirs) => match session::sources::Sources::with_dirs(dirs.clone()) {
            Ok(mut sources) => {
                if let Some(local) = default_local_dir {
                    sources.attach_existing_default_local(local);
                }
                sources
            }
            Err(error) => {
                eprintln!("library sources unavailable: {error}");
                session::sources::Sources::unavailable(error.to_string())
            }
        },
        None => session::sources::Sources::from_env().unwrap_or_else(|error| {
            eprintln!("library sources unavailable: {error}");
            session::sources::Sources::unavailable(error.to_string())
        }),
    };
    let settings = sources.settings().clone();
    // The engine takes the user's Settings as the app's does (a waiver's
    // required reason, the checks' settings); without them the checks
    // report each impedance target they cannot check.
    if let Err(error) = settings.configure(
        &mut engine,
        sparksmith_io::settings::SettingsDefaults::shipped,
    ) {
        eprintln!("settings unavailable: {error}");
    }
    let online = build_online_source(offline, env_offline, dirs.as_ref(), &settings);
    let mut session = Session::with_sources(engine, sources);
    session.set_online(online);
    session.attach_workflow_driver(Some(Box::new(
        sparksmith_assist::engine::SessionWorkflowDriver::new(),
    )));
    session
}

/// A session over the user's library sources (`SPARKSMITH_CONFIG_DIR` and
/// `SPARKSMITH_CACHE_DIR` when set) and Sparksmith Hub online catalog unless
/// `offline` or `SPARKSMITH_OFFLINE=1` or opted out in user settings.
fn user_session(engine: Engine, offline: bool) -> Session {
    let dirs = sparksmith_io::settings::UserDirs::from_env().ok();
    let default_local = dirs
        .as_ref()
        .map(sparksmith_io::settings::UserDirs::default_local_library_dir);
    let mut session = user_session_for(
        engine,
        dirs,
        default_local.as_deref(),
        offline,
        sparksmith_io::settings::is_offline_env(),
    );
    if let Ok(data) = sparksmith_io::settings::UserDirs::data_from_env() {
        let personal = data.join(session::sources::PERSONAL_LIBRARY);
        let sources = std::mem::take(session.sources_mut()).with_personal(Some(personal));
        session.set_sources(sources);
    }
    session
}

/// The new project a session starts with. When the user's default fab
/// profile does not read, it says so and holds no project: what needs rules
/// is refused, `project.new` names the profile, and files open.
fn starting_engine(
    context: &std::sync::Arc<sparksmith_core::library::standards::Context>,
) -> sparksmith_io::Result<Engine> {
    sparksmith_io::new_project::engine(context).or_else(|error| {
        eprintln!("no new project: the default fab profile could not be read: {error}");
        sparksmith_io::new_project::empty_engine(context)
    })
}

/// Resolve `path` to an absolute path with `.` and `..` collapsed so
/// `--allow-folder` and opened project paths match `gate::lexical`.
fn normalize_absolute(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    if let Ok(real) = std::fs::canonicalize(path) {
        return Ok(real);
    }
    let abs = std::path::absolute(path)?;
    let mut out = std::path::PathBuf::new();
    for component in abs.components() {
        match component {
            std::path::Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            std::path::Component::RootDir => out.push(component.as_os_str()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

/// A session, optionally starting from a project file.
fn open(path: Option<&String>) -> Result<Session> {
    open_with_offline(path, false)
}

/// [`open`] with an explicit `--offline` flag disabling Sparksmith Hub queries.
fn open_with_offline(path: Option<&String>, offline: bool) -> Result<Session> {
    let context = context()?;
    let mut session = user_session(
        match path {
            Some(_) => sparksmith_io::new_project::empty_engine(&context)?,
            None => starting_engine(&context)?,
        },
        offline,
    );
    if let Some(path) = path {
        let resolved = normalize_absolute(std::path::Path::new(path))?;
        let revision = session.engine().revision();
        execute(
            &mut session,
            json!({"command": "project.open", "params": {"expected_revision": revision, "path": resolved}}),
        )?;
    }
    Ok(session)
}

/// The `mcp` and `stdio` commands' arguments. Both are gated by
/// [`McpOptions::policy`], in auto-allow-edits without a mode; only
/// `stdio --operator` is not, for a person running their own script.
#[derive(Debug, Default, PartialEq)]
struct McpOptions {
    mode: Option<Mode>,
    /// `--operator`: the person's own script, ungated (`stdio` only).
    operator: bool,
    folders: Vec<String>,
    project: Option<String>,
    bench_trace: Option<std::path::PathBuf>,
    bench_detail: Option<session::SchemaDetail>,
    /// `--wire-log`: every line in and out, in a new file (`mcp` only).
    wire_log: Option<std::path::PathBuf>,
    /// `--no-script`: omit the `script` verb from `tools/list` and refuse calls
    /// with `script.disabled` (`mcp` only).
    no_script: bool,
    /// `--offline`: disable the Sparksmith Hub online parts registry.
    offline: bool,
}

impl McpOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut options = Self::default();
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = |flag: &str| {
                args.next()
                    .ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))
            };
            match arg.as_str() {
                "--permission-mode" => {
                    options.mode = Some(value("--permission-mode")?.parse::<Mode>()?);
                }
                "--allow-folder" => options.folders.push(value("--allow-folder")?.clone()),
                "--bench-trace" => options.bench_trace = Some(value("--bench-trace")?.into()),
                "--wire-log" => options.wire_log = Some(value("--wire-log")?.into()),
                "--no-script" => options.no_script = true,
                "--offline" => options.offline = true,
                "--bench-detail" => {
                    options.bench_detail = Some(serde_json::from_value(serde_json::json!(value(
                        "--bench-detail"
                    )?))?)
                }
                "--operator" => options.operator = true,
                other if other.starts_with("--") || options.project.is_some() => {
                    return Err(format!("unexpected argument {other}\n{USAGE}").into());
                }
                _ => options.project = Some(arg.clone()),
            }
        }
        if options.bench_detail.is_some() && options.bench_trace.is_none() {
            return Err("--bench-detail requires --bench-trace".into());
        }
        if options.operator && (options.mode.is_some() || !options.folders.is_empty()) {
            return Err(format!(
                "--operator is ungated; it takes no --permission-mode or --allow-folder\n{USAGE}"
            )
            .into());
        }
        Ok(options)
    }

    /// The gate's policy, in the given mode or [`Mode::default`]; the folder
    /// of a project named here is allowed, as the user just chose that file.
    fn policy(&self) -> Result<Grant> {
        let mode = self.mode.unwrap_or_default();
        let mut folders = Vec::new();
        for folder in &self.folders {
            folders.push(normalize_absolute(std::path::Path::new(folder))?);
        }
        if let Some(project) = &self.project
            && let Some(folder) = normalize_absolute(std::path::Path::new(project))?.parent()
        {
            folders.push(folder.to_path_buf());
        }
        Ok(Grant::new(mode, folders))
    }

    /// The gate for `stdio`: [`McpOptions::policy`], as for `mcp`, unless
    /// `--operator` names the person's own script.
    fn stdio_policy(&self) -> Result<Option<Grant>> {
        if self.bench_trace.is_some() || self.wire_log.is_some() || self.no_script {
            return Err("--bench-trace, --wire-log and --no-script are available for mcp".into());
        }
        if self.operator {
            Ok(None)
        } else {
            Ok(Some(self.policy()?))
        }
    }
}

fn run() -> Result<()> {
    if std::env::args().nth(1).is_some_and(|a| a == "--version") {
        println!(
            "{} {}",
            sparksmith_core::product::NAME,
            sparksmith_core::product::version()
        );
        return Ok(());
    }
    // The standards and materials every engine of this run draws on, from
    // the shipped library: current on this thread for the whole run, and
    // handed to every engine it makes.
    let shipped = sparksmith_io::standards::shipped_context()?;
    let _context = shipped.enter();
    // What a new project starts with (fab profile, stackup, board size),
    // from the shipped library, once.
    sparksmith_io::new_project::shipped()?;
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [command] if command == "commands" => print(&session::schemas()),
        [command, rest @ ..] if command == "stdio" => {
            let options = McpOptions::parse(rest)?;
            stdio(
                open_with_offline(options.project.as_ref(), options.offline)?,
                options.stdio_policy()?.as_ref(),
                io::stdin().lock(),
                io::stdout().lock(),
            )
        }
        [command, live, rest @ ..] if command == "mcp" && live == "--live" => {
            let (mut port, mut wire_log, mut no_script) = (None, None, false);
            let mut flags = rest.iter();
            while let Some(flag) = flags.next() {
                match flag.as_str() {
                    "--port" => {
                        let Some(given) = flags.next() else {
                            return Err(format!("--port needs a value\n{USAGE}").into());
                        };
                        port = Some(
                            given
                                .parse::<u16>()
                                .map_err(|_| format!("--port takes a port number, not {given}"))?,
                        );
                    }
                    "--wire-log" => {
                        let Some(path) = flags.next() else {
                            return Err(format!("--wire-log needs a value\n{USAGE}").into());
                        };
                        wire_log = Some(std::path::PathBuf::from(path));
                    }
                    "--no-script" => no_script = true,
                    _ => return Err(format!("unexpected arguments after --live\n{USAGE}").into()),
                }
            }
            let client = live::Client::find(&live::APP, port, None)?;
            let server = mcp::Server::live(client)?.with_script(!no_script);
            let server = match wire_log {
                Some(path) => wire_logged(server, &path)?,
                None => server,
            };
            Ok(server.serve_stdio()?)
        }
        [command, rest @ ..] if command == "mcp" => {
            let options = McpOptions::parse(rest)?;
            if options.operator {
                return Err(format!("--operator is for stdio only\n{USAGE}").into());
            }
            let session = open_with_offline(options.project.as_ref(), options.offline)?;
            // Projects the client opens or creates later start like this
            // one: the run's standards, the user's sources and settings.
            let context = context()?;
            let offline = options.offline;
            let new_session = move || match starting_engine(&context) {
                Ok(engine) => user_session(engine, offline),
                Err(error) => {
                    eprintln!("new projects start without the shipped defaults: {error}");
                    Session::lending()
                }
            };
            let server =
                mcp::Server::with_new_projects(session, options.policy()?, Box::new(new_session))?
                    .with_script(!options.no_script);
            let server = match options.bench_trace {
                Some(path) => {
                    server.with_bench_trace(&path, options.bench_detail.unwrap_or_default())?
                }
                None => server,
            };
            let server = match options.wire_log {
                Some(path) => wire_logged(server, &path)?,
                None => server,
            };
            Ok(server.serve_stdio()?)
        }
        [command, path, rest @ ..]
            if ["showcase", "parts"].contains(&command.as_str())
                && (rest.is_empty()
                    || (command == "showcase" && rest.len() == 2 && rest[0] == "--profile")) =>
        {
            if std::path::Path::new(path).try_exists()? {
                return Err("output exists; choose a new .sparksmith filename".into());
            }
            let engine = if command == "showcase" {
                let choice = rest.get(1).map(String::as_str);
                session::showcase(
                    context()?,
                    &sparksmith_io::new_project::shipped()?.presets,
                    sparksmith_io::rule_profiles::for_new_board_from_env(choice)?,
                )?
            } else {
                // The parts on a new project's board and rules.
                let board = &sparksmith_io::new_project::shipped()?.board;
                let mut file = sparksmith_io::new_project::engine(&context()?)?.to_file();
                let mut project = sparksmith_core::catalog::synthetic::project(24, board)?;
                project.rules = file.project.rules;
                project.stackup = file.project.stackup;
                file.project = project;
                sparksmith_io::new_project::open(file, &context()?)?
            };
            let mut session = Session::new(engine);
            let saved = execute(
                &mut session,
                json!({"command": "project.save", "params": {"path": path}}),
            )?;
            print(&json!({"saved": saved, "document": session.snapshot()}))
        }
        [command, path, rest @ ..] if command == "sample-library" && rest.len() <= 1 => {
            sample_library(path, rest.first().map_or("Example library", String::as_str))
        }
        [command, source, target, rest @ ..] if command == "export" => {
            let mut tier = "mechanical";
            let mut write_anyway = false;
            let mut flags = rest.iter();
            while let Some(flag) = flags.next() {
                match (flag.as_str(), flags.clone().next().map(String::as_str)) {
                    ("--tier", Some(t @ ("mechanical" | "full"))) => {
                        tier = t;
                        flags.next();
                    }
                    ("--write-anyway", _) => write_anyway = true,
                    _ => {
                        return Err(
                            "export: use --tier mechanical or --tier full, and --write-anyway"
                                .into(),
                        );
                    }
                }
            }
            // The new file's extension names its format.
            let format = match std::path::Path::new(target)
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("step") => "step",
                Some("glb") => "glb",
                _ => "solidcraft",
            };
            let mut session = open(Some(source))?;
            print(&execute(
                &mut session,
                json!({"command": "project.export_native",
                       "params": {"path": target, "tier": tier, "format": format,
                                  "write_anyway": write_anyway}}),
            )?)
        }
        [command, source, target, rest @ ..] if command == "export-schematic-pdf" => {
            let sheets = sheet_ids(rest)?;
            let mut session = open(Some(source))?;
            print(&execute(
                &mut session,
                json!({"command": "schematic.export_pdf",
                       "params": {"path": target, "sheets": sheets}}),
            )?)
        }
        [command, source, rest @ ..] if command == "check-bodies" && rest.len() <= 1 => {
            let all = match rest {
                [] => false,
                [flag] if flag == "--all" => true,
                _ => return Err("check-bodies: the only flag is --all".into()),
            };
            let session = open(Some(source))?;
            print(&check_bodies::report(session.engine().project(), all))
        }
        [command, rest @ ..] if command == "fab" => fab::command(rest),
        [command, rest @ ..] if command == "panel" => panel::run(rest),
        [command, rest @ ..] if command == "assembly" => assembly::run(rest),
        [command, rest @ ..] if command == "pinout" => pinout::run(rest),
        [command, rest @ ..] if command == "firmware" => firmware::run(rest),
        [command, rest @ ..] if command == "fab-profile" => fab_profile::run(rest),
        [command, rest @ ..] if command == "stackup" => stackup::run(rest),
        [command, rest @ ..] if command == "design-body" => design_body::run(rest),
        [command, rest @ ..] if command == "llm-key" => models::key(rest),
        [command, rest @ ..] if command == "llm-preflight" => models::preflight(rest),
        [command, rest @ ..] if command == "llm-profile" => models::profile(rest),
        [command, rest @ ..] if command == "review-diff" => review_diff::run(rest),
        [command, rest @ ..] if command == "part" => part::run(rest),
        [command, rest @ ..] if command == "plugin" => plugin::run(rest),
        [command, rest @ ..] if command == "workflow" => workflow_driver::run(rest),
        [command, rest @ ..] if command == "render" => render::run(rest),
        [command, rest @ ..] if command == "mcp-replay" => replay::run(rest),
        [command, rest @ ..] if command == "run-inspect" => run_inspect::inspect(rest),
        [command, rest @ ..] if command == "run-faults" => run_inspect::faults(rest),
        [command, rest @ ..] if command == "script" => script::run(rest),
        [command, rest @ ..] if command == "sync" => sync::run(rest),
        _ => Err(usage().into()),
    }
}

/// `server` recording its wire in a new file at `path`.
fn wire_logged(server: mcp::Server, path: &std::path::Path) -> Result<mcp::Server> {
    server
        .with_wire_log(path)
        .map_err(|error| format!("--wire-log {}: {error}", path.display()).into())
}

/// Sheet IDs from `--sheet ID` pairs.
fn sheet_ids(args: &[String]) -> Result<Vec<u32>> {
    let mut sheets = Vec::new();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match (flag.as_str(), rest.next()) {
            ("--sheet", Some(id)) => sheets.push(
                id.parse()
                    .map_err(|_| format!("--sheet takes a sheet ID, not {id}"))?,
            ),
            _ => return Err(usage().into()),
        }
    }
    Ok(sheets)
}

/// Write the synthetic catalog (24 components plus generic components and
/// `ExampleCo` Parts) to a new library folder through the same requests the
/// JSON transports use. The user's settings are not changed.
fn sample_library(path: &str, name: &str) -> Result<()> {
    if std::path::Path::new(path).try_exists()? {
        return Err("output exists; choose a new folder".into());
    }
    let engine = sparksmith_io::new_project::open(
        sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project_with_parts(
                24,
                &sparksmith_io::new_project::shipped()?.board,
            )?,
            drafts: Default::default(),
        },
        &context()?,
    )?;
    let mut session = Session::new(engine);
    print(&session::publish_library(&mut session, path, name)?)
}

/// JSON lines from `input`, replies to `output`, gated as a model's under
/// `policy`; `None` only for `--operator`.
fn stdio(
    mut session: Session,
    policy: Option<&Grant>,
    mut input: impl io::BufRead,
    mut output: impl Write,
) -> Result<()> {
    let caller = policy.map_or(Caller::Operator, Caller::Model);
    let mut render_host = render::HeadlessRenderHost;
    while let Some(line) = lines::next(&mut input, MAX_REQUEST)? {
        let reply = match line {
            lines::Line::Text(text) if text.trim().is_empty() => continue,
            lines::Line::Text(text) => match serde_json::from_str::<Value>(&text) {
                Ok(request) => session.respond_with_window(caller, Some(&mut render_host), request),
                Err(error) => failure("malformed_request", &error.to_string()),
            },
            lines::Line::TooLarge => failure("limit_exceeded", "request exceeds 4 MiB"),
            lines::Line::NotUtf8 => failure("malformed_request", "request is not UTF-8"),
        };
        serde_json::to_writer(&mut output, &reply)?;
        writeln!(output)?;
        output.flush()?;
    }
    Ok(())
}

fn failure(code: &str, message: &str) -> Value {
    json!({"ok": false, "error": {"code": code, "message": message}})
}

#[cfg(test)]
mod mcp_option_tests {
    use super::*;

    /// `path` made absolute on this platform: Windows needs a drive, so
    /// `/work` becomes `C:/work` there.
    fn abs(path: &str) -> String {
        if cfg!(windows) {
            format!("C:{path}")
        } else {
            path.to_owned()
        }
    }

    fn parse(args: &[&str]) -> Result<McpOptions> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        McpOptions::parse(&args)
    }

    /// I-A1: without a mode an MCP server and `stdio` are both gated, in
    /// auto-allow-edits within the project's folder, so what needs asking
    /// and the never class are refused; only `stdio --operator` is not.
    #[test]
    fn without_a_mode_the_server_allows_edits_only() -> Result<()> {
        let policy = parse(&[])?.policy()?;
        assert_eq!(policy.mode, Mode::AutoAllowEdits);
        assert!(policy.folders.is_empty());
        let (project, board) = (abs("/work/board/x.sparksmith"), abs("/work/board"));
        let policy = parse(&[&project])?.policy()?;
        assert_eq!(policy.mode, Mode::AutoAllowEdits);
        assert_eq!(policy.folders, [std::path::PathBuf::from(&board)]);
        let gated = parse(&[&project])?.stdio_policy()?;
        assert_eq!(gated.as_ref().map(|p| p.mode), Some(Mode::AutoAllowEdits));
        assert_eq!(
            gated.map(|p| p.folders),
            Some(vec![std::path::PathBuf::from(&board)])
        );
        assert!(
            parse(&["--operator", "board.sparksmith"])?
                .stdio_policy()?
                .is_none()
        );
        let gated = parse(&["--permission-mode", "ask-every-time"])?.stdio_policy()?;
        assert_eq!(gated.map(|p| p.mode), Some(Mode::AskEveryTime));
        Ok(())
    }

    #[test]
    fn a_mode_gates_within_the_named_folders_and_the_projects() -> Result<()> {
        let options = parse(&[
            "--permission-mode",
            "allow-all",
            "--allow-folder",
            &abs("/work/out"),
            &abs("/work/board/x.sparksmith"),
        ])?;
        let policy = options.policy()?;
        assert_eq!(policy.mode, Mode::AllowAll);
        assert_eq!(
            policy.folders,
            [
                std::path::PathBuf::from(abs("/work/out")),
                std::path::PathBuf::from(abs("/work/board"))
            ]
        );
        Ok(())
    }

    #[test]
    fn bad_arguments_are_refused() {
        assert!(parse(&["--permission-mode", "yolo"]).is_err());
        assert!(parse(&["--permission-mode"]).is_err());
        assert!(parse(&["--operator", "--permission-mode", "allow-all"]).is_err());
        assert!(parse(&["--operator", "--allow-folder", "/x"]).is_err());
        assert!(parse(&["a.sparksmith", "b.sparksmith"]).is_err());
        assert!(parse(&["--gate"]).is_err());
        assert!(parse(&["--wire-log"]).is_err());
    }

    /// The wire log is the MCP server's: `mcp` takes the file, `stdio`
    /// refuses the flag.
    #[test]
    fn the_wire_log_is_for_mcp_only() -> Result<()> {
        let options = parse(&["--wire-log", "wire.jsonl", "--permission-mode", "allow-all"])?;
        assert_eq!(
            options.wire_log.as_deref(),
            Some(std::path::Path::new("wire.jsonl"))
        );
        assert!(options.policy().is_ok());
        assert!(options.stdio_policy().is_err());
        assert!(parse(&[])?.wire_log.is_none());
        let no_script = parse(&["--no-script"])?;
        assert!(no_script.no_script);
        assert!(no_script.policy().is_ok());
        assert!(no_script.stdio_policy().is_err());
        Ok(())
    }

    /// The replies `stdio` gives to `requests` under the options `args`.
    fn replies(args: &[&str], requests: &[Value]) -> Result<Vec<Value>> {
        let options = parse(args)?;
        let input: String = requests.iter().map(|r| format!("{r}\n")).collect();
        let mut output = Vec::new();
        stdio(
            Session::new(Engine::default()),
            options.stdio_policy()?.as_ref(),
            input.as_bytes(),
            &mut output,
        )?;
        let text = String::from_utf8(output)?;
        Ok(text
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?)
    }

    /// Without flags `stdio` is a model's: the never class and a relative
    /// path are refused, as on `mcp`, and an edit still runs.
    #[test]
    fn stdio_without_flags_refuses_the_never_class() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().display().to_string();
        let replies = replies(
            &[],
            &[
                json!({"command": "library.favourite", "params": {
                    "key": {"source": "project", "lineage": 1}, "favourite": true}}),
                json!({"command": "project.save", "params": {"path": "board.sparksmith"}}),
                json!({"command": "project.apply", "params": {"expected_revision": 0, "operation": {
                    "editor": "Schematic",
                    "operation": {"command": "project.rename", "params": {"name": "Board"}}}}}),
            ],
        )?;
        assert_eq!(replies[0]["error"]["code"], "gate.never");
        assert_eq!(replies[1]["error"]["code"], "gate.path_outside");
        assert_eq!(replies[2]["ok"], true, "{}", replies[2]);
        let allow_all = replies_of_allow_all(&folder)?;
        assert_eq!(allow_all["error"]["code"], "gate.never");
        Ok(())
    }

    fn replies_of_allow_all(folder: &str) -> Result<Value> {
        let request = json!({"command": "library.favourite", "params": {
            "key": {"source": "project", "lineage": 1}, "favourite": true}});
        let mut replies = replies(
            &["--permission-mode", "allow-all", "--allow-folder", folder],
            &[request],
        )?;
        Ok(replies.remove(0))
    }

    /// `--operator` is the person's own script: the never class runs.
    #[test]
    fn stdio_operator_runs_every_class() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("library").display().to_string();
        let engine = Engine::from_file(sparksmith_core::format::EditorFile {
            version: sparksmith_core::format::FILE_VERSION,
            project: sparksmith_core::catalog::synthetic::project_with_parts(
                2,
                &sparksmith_core::NewBoard::fixture(),
            )?,
            drafts: Default::default(),
        })?;
        session::publish_library(&mut Session::new(engine), &folder, "Mine")?;
        let replies = replies(
            &["--operator"],
            &[json!({"command": "library.source.add", "params": {"path": folder}})],
        )?;
        assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
        Ok(())
    }

    #[test]
    fn allow_folder_with_parent_dir_and_relative_save_path_pass_gate() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let sub = dir.path().join("sub");
        let boards = dir.path().join("boards");
        std::fs::create_dir_all(&sub)?;
        std::fs::create_dir_all(&boards)?;
        let with_dotdot = format!("{}/../boards", sub.display());
        let project_path = boards.join("demo.sparksmith");
        let options = parse(&[
            "--permission-mode",
            "allow-all",
            "--allow-folder",
            &with_dotdot,
        ])?;
        let grant = options.policy()?;
        assert!(
            grant.folders.iter().all(|f| !f
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))),
            "normalized grant folders must not retain `..`: {:?}",
            grant.folders
        );
        let save_request = json!({
            "command": "project.save",
            "params": {"path": project_path.display().to_string()}
        });
        let replies = replies(
            &[
                "--permission-mode",
                "allow-all",
                "--allow-folder",
                &with_dotdot,
            ],
            &[save_request],
        )?;
        assert_eq!(replies[0]["ok"], true, "{}", replies[0]);
        Ok(())
    }

    #[test]
    fn offline_flag_parses_for_mcp_and_stdio() -> Result<()> {
        let mcp_opts = parse(&["--offline", "--permission-mode", "allow-all"])?;
        assert!(mcp_opts.offline);
        assert!(mcp_opts.policy().is_ok());

        let stdio_opts = parse(&["--operator", "--offline"])?;
        assert!(stdio_opts.offline);
        assert!(stdio_opts.stdio_policy()?.is_none());

        assert!(!parse(&[])?.offline);
        Ok(())
    }

    #[test]
    fn user_session_attaches_hub_online_by_default_and_respects_offline_and_opt_out() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let dirs = sparksmith_io::settings::UserDirs {
            config: dir.path().join("config"),
            cache: dir.path().join("cache"),
        };
        let local_lib = dir
            .path()
            .join("data")
            .join(sparksmith_io::settings::DEFAULT_LOCAL_LIBRARY_DIR);
        sparksmith_io::library_folder::create_folder(
            &local_lib,
            sparksmith_io::settings::DEFAULT_LOCAL_LIBRARY_NAME,
        )?;

        // Default: online Hub source attached, existing default local library auto-loaded!
        let default_sess = user_session_for(
            Engine::default(),
            Some(dirs.clone()),
            Some(&local_lib),
            false,
            false,
        );
        assert_eq!(
            default_sess.online_source().map(|o| o.name()),
            Some("hub.sparksmith.io".to_owned()),
            "default headless session should attach Sparksmith Hub online source"
        );
        assert!(
            default_sess.sources().default_local_library().is_some(),
            "existing default local library on disk should be auto-loaded"
        );

        // `--offline`: no online source attached.
        let cli_offline = user_session_for(
            Engine::default(),
            Some(dirs.clone()),
            Some(&local_lib),
            true,
            false,
        );
        assert!(cli_offline.online_source().is_none());

        // `SPARKSMITH_OFFLINE=1`: no online source attached.
        let env_offline = user_session_for(
            Engine::default(),
            Some(dirs.clone()),
            Some(&local_lib),
            false,
            true,
        );
        assert!(env_offline.online_source().is_none());

        // Explicit user opt-out in settings.json (`enabled: false`): no online source attached.
        let opted_out_settings = sparksmith_io::settings::UserSettings {
            registries: vec![sparksmith_io::settings::RegistrySetting {
                url: sparksmith_io::settings::DEFAULT_REGISTRY_URL.to_owned(),
                enabled: false,
            }],
            ..sparksmith_io::settings::UserSettings::default()
        };
        sparksmith_io::settings::write_settings(&dirs.settings_path(), &opted_out_settings)?;
        let opted_out = user_session_for(
            Engine::default(),
            Some(dirs),
            Some(&local_lib),
            false,
            false,
        );
        assert!(opted_out.online_source().is_none());
        Ok(())
    }
}
