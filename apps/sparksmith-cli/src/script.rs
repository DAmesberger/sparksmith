//! `script`: run a sandboxed QuickJS workflow script against a `.sparksmith`
//! project file from the command line.
use super::{Result, execute, normalize_absolute, open, print};
use serde_json::{Value, json};
use sparksmith_automation::front::{Call, CallCx, NoOne, Surface};
use sparksmith_automation::mcp::desk::Calls;
use sparksmith_automation::mcp::script::{self, MAX_SCRIPT_BYTES, ScriptArgs};
use sparksmith_automation::{Grant, Mode, Principal, Session, front};
use sparksmith_core::product::SHORT_NAME as CLI;
use std::io::Read as _;
use std::path::Path;

pub const USAGE: &str =
    "script FILE.sparksmith (--file PATH.js | --code JS) [--input JSON] [--read-only] [--dry-run] [--save]
                                   run a sandboxed QuickJS (ES2023) workflow script against
                                   FILE.sparksmith and print its JSON result; --save writes
                                   the modified project back to FILE.sparksmith";

#[derive(Debug, Default, PartialEq)]
struct ScriptCliOptions {
    project: Option<String>,
    file: Option<String>,
    code: Option<String>,
    input: Option<Value>,
    read_only: bool,
    dry_run: bool,
    save: bool,
}

impl ScriptCliOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut opts = Self::default();
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let mut value = |flag: &str| {
                iter.next()
                    .ok_or_else(|| format!("{flag} needs a value\nusage: {CLI} {USAGE}"))
            };
            match arg.as_str() {
                "--file" => opts.file = Some(value("--file")?.clone()),
                "--code" => opts.code = Some(value("--code")?.clone()),
                "--input" => {
                    let raw = value("--input")?;
                    let parsed: Value = serde_json::from_str(raw)
                        .map_err(|e| format!("--input is not valid JSON: {e}"))?;
                    opts.input = Some(parsed);
                }
                "--read-only" => opts.read_only = true,
                "--dry-run" => opts.dry_run = true,
                "--save" => opts.save = true,
                other if other.starts_with("--") || opts.project.is_some() => {
                    return Err(format!("unexpected argument {other}\nusage: {CLI} {USAGE}").into());
                }
                _ => opts.project = Some(arg.clone()),
            }
        }
        if opts.project.is_none() {
            return Err(format!("missing project path\nusage: {CLI} {USAGE}").into());
        }
        match (&opts.file, &opts.code) {
            (None, None) => {
                return Err(
                    format!("give --file PATH.js or --code JS\nusage: {CLI} {USAGE}").into(),
                );
            }
            (Some(_), Some(_)) => {
                return Err("give either --file or --code, not both".into());
            }
            _ => {}
        }
        if opts.save && (opts.read_only || opts.dry_run) {
            return Err("--save cannot be combined with --read-only or --dry-run".into());
        }
        Ok(opts)
    }
}

fn read_script_file(path: &Path) -> Result<String> {
    let mut text = String::new();
    let max = (MAX_SCRIPT_BYTES as u64).saturating_add(1);
    std::fs::File::open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?
        .take(max)
        .read_to_string(&mut text)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if text.len() > MAX_SCRIPT_BYTES {
        return Err(format!(
            "{}: script exceeds {MAX_SCRIPT_BYTES} bytes",
            path.display()
        )
        .into());
    }
    Ok(text)
}

/// Adapts one CLI [`Session`] to [`Calls`] under a local [`Grant`].
struct SessionCalls<'a> {
    session: &'a mut Session,
    grant: Grant,
}

impl SessionCalls<'_> {
    fn dispatch_call(&mut self, call: Call) -> Value {
        let cx = CallCx {
            who: Principal::LocalAgent { grant: &self.grant },
            asker: &mut NoOne,
            verbose: false,
            window: None,
        };
        front::envelope(self.session.call(cx, call))
    }
}

impl Calls for SessionCalls<'_> {
    fn call(&mut self, _project: Option<&str>, call: Call) -> Value {
        self.dispatch_call(call)
    }

    fn catalog(&mut self, call: Call) -> Value {
        self.dispatch_call(call)
    }

    fn open(&mut self, mut call: Call) -> Value {
        call.expected_revision
            .get_or_insert(self.session.engine().revision());
        self.dispatch_call(call)
    }

    fn is_live(&self) -> bool {
        false
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let opts = ScriptCliOptions::parse(args)?;
    let project_path = opts
        .project
        .as_ref()
        .ok_or_else(|| format!("missing project path\nusage: {CLI} {USAGE}"))?;
    let code = match (&opts.file, &opts.code) {
        (Some(path), None) => read_script_file(Path::new(path))?,
        (None, Some(inline)) => inline.clone(),
        _ => return Err("give either --file or --code".into()),
    };

    let resolved = normalize_absolute(Path::new(project_path))?;
    let folders = resolved
        .parent()
        .map(|p| vec![p.to_path_buf()])
        .unwrap_or_default();
    let mut session = open(Some(project_path))?;

    let reply = run_on_session(
        &mut session,
        Grant::new(Mode::AllowAll, folders),
        ScriptArgs {
            project: None,
            code,
            input: opts.input,
            read_only: opts.read_only,
            dry_run: opts.dry_run,
        },
    );
    if reply["ok"] != true {
        return Err(reply["error"].to_string().into());
    }
    if opts.save {
        execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": resolved}}),
        )?;
    }
    print(&reply["result"])
}

fn run_on_session(session: &mut Session, grant: Grant, args: ScriptArgs) -> Value {
    let mut calls = SessionCalls { session, grant };
    script::run(&mut calls, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_core::Engine;

    #[test]
    fn parse_validates_flags_and_combinations() -> Result<()> {
        let parse = |args: &[&str]| {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            ScriptCliOptions::parse(&owned)
        };

        let ok = parse(&[
            "board.sparksmith",
            "--code",
            "return input.n + 1;",
            "--input",
            r#"{"n": 41}"#,
            "--read-only",
        ])?;
        assert_eq!(ok.project.as_deref(), Some("board.sparksmith"));
        assert_eq!(ok.code.as_deref(), Some("return input.n + 1;"));
        assert_eq!(ok.input, Some(json!({"n": 41})));
        assert!(ok.read_only);
        assert!(!ok.dry_run);
        assert!(!ok.save);

        let with_file = parse(&["board.sparksmith", "--file", "work.js", "--save"])?;
        assert_eq!(with_file.file.as_deref(), Some("work.js"));
        assert!(with_file.save);

        assert!(parse(&[]).is_err());
        assert!(parse(&["board.sparksmith"]).is_err());
        assert!(parse(&["board.sparksmith", "--code", "1", "--file", "a.js"]).is_err());
        assert!(parse(&["board.sparksmith", "--code", "1", "--read-only", "--save"]).is_err());
        assert!(parse(&["board.sparksmith", "--code", "1", "--dry-run", "--save"]).is_err());
        assert!(parse(&["board.sparksmith", "--code", "1", "--input", "{bad"]).is_err());
        Ok(())
    }

    #[test]
    fn script_subcommand_runs_and_saves_project_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_file = dir.path().join("demo.sparksmith");
        let script_file = dir.path().join("resize.js");

        let mut seed = Session::new(Engine::default());
        execute(
            &mut seed,
            json!({"command": "project.save", "params": {"path": project_file}}),
        )?;
        std::fs::write(
            &script_file,
            r#"
            const before = api.query("project.inspect", { at: "/project/board_size" });
            const applied = api.apply([{ op: "board.set_rectangle", params: { size: [input.w, input.h] } }]);
            api.log("resized", input.w, input.h);
            return { before: before.value, after_rev: applied.revision };
            "#,
        )?;

        let mut session = Session::new(Engine::default());
        let rev = session.engine().revision();
        execute(
            &mut session,
            json!({"command": "project.open", "params": {"expected_revision": rev, "path": project_file}}),
        )?;
        let reply = run_on_session(
            &mut session,
            Grant::new(Mode::AllowAll, [dir.path().to_path_buf()]),
            ScriptArgs {
                project: None,
                code: read_script_file(&script_file)?,
                input: Some(json!({"w": 55.0, "h": 35.0})),
                read_only: false,
                dry_run: false,
            },
        );
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["result"]["logs"], json!(["resized 55 35"]));
        assert_eq!(reply["result"]["calls"], 2);

        execute(
            &mut session,
            json!({"command": "project.save", "params": {"path": project_file}}),
        )?;

        let mut reopened = Session::new(Engine::default());
        let rev = reopened.engine().revision();
        execute(
            &mut reopened,
            json!({"command": "project.open", "params": {"expected_revision": rev, "path": project_file}}),
        )?;
        let inspected = execute(
            &mut reopened,
            json!({"command": "project.inspect", "params": {"at": "/project/board_size"}}),
        )?;
        assert_eq!(
            inspected["value"],
            json!({"x_nm": 55_000_000, "y_nm": 35_000_000})
        );
        Ok(())
    }
}
