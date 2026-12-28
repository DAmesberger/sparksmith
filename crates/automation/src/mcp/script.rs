//! Sandboxed QuickJS dynamic workflow runner (`script` verb).
//!
//! Executes an ES2023 strict-mode JavaScript function body `(api, input)` inside
//! `sparksmith-script` (QuickJS-ng 0.17.0 compiled to Wasm on `wasmi`), with a
//! 100% safe synchronous `mpsc` bridge inside `std::thread::scope` back to the
//! caller's `&mut dyn Calls` (including `!Send` desktop `WindowHost` / `Asker`).
//!
//! Every `api.*` call re-enters [`super::tools::dispatch`] → [`Calls`] →
//! [`crate::front::Surface::call`], preserving full `Gate`, `Grant`, `Asker`,
//! `live.busy`, and revision checks with zero privilege bypass.
use super::catalog;
use super::desk::{self, Calls};
use super::tools::{self, ACT, APPLY, DESCRIBE, FIND, QUERY, SHOW};
use crate::front::Call;
use crate::session::metadata::EntryMeta;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sparksmith_script::{EvalOutcome, HostApi, HostError, Limits, Sandbox, ScriptError};
use std::sync::mpsc;

/// Maximum JavaScript source length, in bytes (64 KiB).
pub const MAX_SCRIPT_BYTES: usize = 64 * 1024;
/// Fuel budget for syntax checking / compiling one workflow script.
pub const SCRIPT_COMPILE_FUEL: u64 = 100_000_000;
/// Fuel budget for executing one workflow script.
pub const SCRIPT_EVAL_FUEL: u64 = 1_000_000_000;
/// Maximum engine/catalog host calls (`query`, `apply`, `act`, `find`,
/// `describe`, `show`) a single script invocation may issue.
pub const MAX_HOST_CALLS: usize = 128;
/// Maximum log lines recorded via `api.log(...)`.
pub const MAX_LOG_ENTRIES: usize = 64;
/// Maximum UTF-8 byte length of one formatted log line.
pub const MAX_LOG_BYTES: usize = 1024;
/// Maximum serialized JSON byte length of the script's return value (256 KiB).
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;

/// Methods exposed on the frozen `api` object passed to scripts.
const API_METHODS: &[&str] = &[
    "query", "apply", "act", "find", "describe", "show", "log", "revision",
];

/// `script` arguments.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScriptArgs {
    #[serde(default)]
    pub project: Option<String>,
    /// JS body (api, input).
    pub code: String,
    /// JSON input.
    #[serde(default)]
    pub input: Option<Value>,
    /// Block edits.
    #[serde(default)]
    pub read_only: bool,
    /// Dry-run edits.
    #[serde(default)]
    pub dry_run: bool,
}

struct HostCallReq {
    method: String,
    args: Vec<Value>,
    reply_tx: mpsc::SyncSender<Result<Value, HostError>>,
}

struct ChannelHost {
    req_tx: mpsc::SyncSender<HostCallReq>,
}

impl HostApi for ChannelHost {
    fn call(&mut self, method: &str, args: &[Value]) -> Result<Value, HostError> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        self.req_tx
            .send(HostCallReq {
                method: method.to_owned(),
                args: args.to_vec(),
                reply_tx,
            })
            .map_err(|_| HostError::Runtime("script host bridge closed".into()))?;
        reply_rx
            .recv()
            .map_err(|_| HostError::Runtime("script host bridge dropped reply".into()))?
    }
}

/// Wraps a `Calls` host to attach an open script-level undo turn to edits.
struct TurnScopedCalls<'a> {
    inner: &'a mut dyn Calls,
    turn: Option<&'a str>,
}

impl Calls for TurnScopedCalls<'_> {
    fn call(&mut self, project: Option<&str>, mut call: Call) -> Value {
        if call.turn.is_none()
            && !call.dry_run
            && let Some(turn) = self.turn
        {
            call.turn = Some(turn.to_owned());
        }
        self.inner.call(project, call)
    }

    fn catalog(&mut self, call: Call) -> Value {
        self.inner.catalog(call)
    }

    fn open(&mut self, call: Call) -> Value {
        self.inner.open(call)
    }

    fn is_live(&self) -> bool {
        self.inner.is_live()
    }

    fn reaches(&self, entry: &EntryMeta) -> bool {
        self.inner.reaches(entry)
    }

    fn active_turn(&self) -> Option<&str> {
        self.turn.or_else(|| self.inner.active_turn())
    }
}

struct Bridge<'a> {
    calls: &'a mut dyn Calls,
    explicit_project: Option<String>,
    project: Option<String>,
    revision: Option<u64>,
    read_only: bool,
    dry_run: bool,
    calls_used: usize,
    logs: Vec<String>,
    /// Synthetic undo turn opened by this script when the caller had none:
    /// `(project_handle, turn_id)`.
    opened_turn: Option<(Option<String>, String)>,
    /// Last structured host error `(code, formatted_message)` so uncaught
    /// refusals (`script.read_only`, `script.call_limit`, `gate.*`) preserve
    /// their exact diagnostic code.
    last_host_err: Option<(String, String)>,
}

impl<'a> Bridge<'a> {
    fn new(calls: &'a mut dyn Calls, args: &ScriptArgs) -> Self {
        Self {
            calls,
            explicit_project: args.project.clone(),
            project: args.project.clone(),
            revision: None,
            read_only: args.read_only,
            dry_run: args.dry_run,
            calls_used: 0,
            logs: Vec::new(),
            opened_turn: None,
            last_host_err: None,
        }
    }

    fn handle(&mut self, method: &str, args: &[Value]) -> Result<Value, HostError> {
        match method {
            "log" => Ok(self.handle_log(args)),
            "revision" => Ok(self.revision.map_or(Value::Null, Value::from)),
            "query" => self.handle_query(args),
            "apply" => self.handle_apply(args),
            "act" => self.handle_act(args),
            "find" => self.handle_find(args),
            "describe" => self.handle_describe(args),
            "show" => self.handle_show(args),
            other => Err(HostError::Runtime(format!("unknown api method '{other}'"))),
        }
    }

    fn check_budget(&mut self) -> Result<(), HostError> {
        if sparksmith_generators::cancel::requested() {
            return Err(HostError::Budget("script cancelled by caller".into()));
        }
        if self.calls_used >= MAX_HOST_CALLS {
            let msg = format!(
                "[script.call_limit] script exceeded the maximum of {MAX_HOST_CALLS} host calls"
            );
            self.last_host_err = Some(("script.call_limit".into(), msg.clone()));
            return Err(HostError::Budget(msg));
        }
        self.calls_used = self.calls_used.saturating_add(1);
        Ok(())
    }

    fn record_host_err(&mut self, code: &str, message: &str) -> HostError {
        let formatted = format!("[{code}] {message}");
        self.last_host_err = Some((code.to_owned(), formatted.clone()));
        HostError::Runtime(formatted)
    }

    fn reply_to_result(
        &mut self,
        reply: &Value,
        update_project: bool,
        update_revision: bool,
    ) -> Result<Value, HostError> {
        if reply["ok"] == true {
            self.last_host_err = None;
            let result = reply.get("result").cloned().unwrap_or(Value::Null);
            if update_project
                && self.project.is_none()
                && let Some(handle) = result.get("project").and_then(Value::as_str)
            {
                self.project = Some(handle.to_owned());
            }
            if update_revision && let Some(rev) = result.get("revision").and_then(Value::as_u64) {
                self.revision = Some(rev);
            }
            Ok(result)
        } else {
            let code = reply["error"]["code"].as_str().unwrap_or("error");
            let message = reply["error"]["message"]
                .as_str()
                .unwrap_or("request failed");
            Err(self.record_host_err(code, message))
        }
    }

    fn fetch_initial_revision(&mut self) -> Result<u64, HostError> {
        let mut inspect_args = Map::new();
        if let Some(p) = &self.project {
            inspect_args.insert("project".into(), json!(p));
        }
        inspect_args.insert("name".into(), json!("project.inspect"));
        inspect_args.insert("params".into(), json!({"at": "/project/name"}));
        let reply = tools::dispatch(self.calls, QUERY, Value::Object(inspect_args))
            .unwrap_or_else(|| desk::failure("script.runtime", "query verb unavailable".into()));
        let result = self.reply_to_result(&reply, true, true)?;
        result
            .get("revision")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                HostError::Runtime(
                    "could not determine project revision from project.inspect".into(),
                )
            })
    }

    fn try_open_turn(&mut self) {
        if self.opened_turn.is_some() || self.calls.active_turn().is_some() {
            return;
        }
        let call = Call {
            entry: "project.turn_begin".into(),
            params: json!({"label": "Script"}),
            project: None,
            expected_revision: None,
            dry_run: false,
            confirm: None,
            turn: None,
            job: false,
        };
        let reply = self.calls.call(self.project.as_deref(), call);
        if reply["ok"] == true
            && let Some(turn_id) = reply["result"]["turn"].as_str()
        {
            let turn_project = reply["result"]["project"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| self.project.clone());
            self.opened_turn = Some((turn_project, turn_id.to_owned()));
        }
    }

    fn close_turn(&mut self) {
        if let Some((turn_project, turn_id)) = self.opened_turn.take() {
            let call = Call {
                entry: "project.turn_end".into(),
                params: json!({"turn": turn_id}),
                project: None,
                expected_revision: None,
                dry_run: false,
                confirm: None,
                turn: None,
                job: false,
            };
            let _ = self.calls.call(turn_project.as_deref(), call);
        }
    }

    fn handle_query(&mut self, args: &[Value]) -> Result<Value, HostError> {
        self.check_budget()?;
        let name = expect_str_arg(args, 0, "api.query(name, params?): name must be a string")?;
        let params = expect_opt_object(args, 1, "api.query: params must be an object")?;
        let mut req = Map::new();
        if let Some(p) = &self.project {
            req.insert("project".into(), json!(p));
        }
        req.insert("name".into(), json!(name));
        req.insert("params".into(), Value::Object(params));
        let reply = tools::dispatch(self.calls, QUERY, Value::Object(req))
            .unwrap_or_else(|| desk::failure("script.runtime", "query verb unavailable".into()));
        self.reply_to_result(&reply, true, true)
    }

    fn handle_apply(&mut self, args: &[Value]) -> Result<Value, HostError> {
        if self.read_only {
            return Err(self.record_host_err(
                "script.read_only",
                "api.apply is disabled because read_only is true",
            ));
        }
        self.check_budget()?;
        let operations = match args.first() {
            Some(Value::Array(ops)) => ops.clone(),
            _ => {
                return Err(HostError::Runtime(
                    "api.apply(operations, opts?): operations must be an array of {op, params?}"
                        .into(),
                ));
            }
        };
        let opts = expect_opt_object(args, 1, "api.apply: opts must be an object")?;
        let mut explicit_rev: Option<u64> = None;
        let mut opts_dry_run = false;
        for (key, value) in &opts {
            match key.as_str() {
                "expected_revision" => {
                    if !value.is_null() {
                        explicit_rev = Some(value.as_u64().ok_or_else(|| {
                            HostError::Runtime(
                                "api.apply: opts.expected_revision must be a non-negative integer"
                                    .into(),
                            )
                        })?);
                    }
                }
                "dry_run" => {
                    if !value.is_null() {
                        opts_dry_run = value.as_bool().ok_or_else(|| {
                            HostError::Runtime("api.apply: opts.dry_run must be a boolean".into())
                        })?;
                    }
                }
                other => {
                    return Err(HostError::Runtime(format!(
                        "api.apply: unknown option '{other}'"
                    )));
                }
            }
        }
        let effective_dry_run = self.dry_run || opts_dry_run;
        let expected_rev = match explicit_rev.or(self.revision) {
            Some(r) => r,
            None => self.fetch_initial_revision()?,
        };
        let is_history_op = operations.len() == 1
            && operations
                .first()
                .and_then(|o| o.get("op"))
                .and_then(Value::as_str)
                .is_some_and(|op| matches!(op, "project.undo" | "project.redo"));
        if !effective_dry_run && !is_history_op {
            self.try_open_turn();
        }

        let mut req = Map::new();
        if let Some(p) = &self.project {
            req.insert("project".into(), json!(p));
        }
        req.insert("expected_revision".into(), json!(expected_rev));
        req.insert("operations".into(), Value::Array(operations));
        if effective_dry_run {
            req.insert("dry_run".into(), json!(true));
        }

        let reply = {
            let turn = if effective_dry_run || is_history_op {
                None
            } else {
                self.opened_turn.as_ref().map(|(_, id)| id.as_str())
            };
            let mut scoped = TurnScopedCalls {
                inner: self.calls,
                turn,
            };
            tools::dispatch(&mut scoped, APPLY, Value::Object(req))
                .unwrap_or_else(|| desk::failure("script.runtime", "apply verb unavailable".into()))
        };
        self.reply_to_result(&reply, true, !effective_dry_run)
    }

    fn handle_act(&mut self, args: &[Value]) -> Result<Value, HostError> {
        if self.read_only || self.dry_run {
            let reason = if self.read_only {
                "api.act is disabled because read_only is true"
            } else {
                "api.act is disabled because dry_run is true"
            };
            return Err(self.record_host_err("script.read_only", reason));
        }
        self.check_budget()?;
        let name = expect_str_arg(args, 0, "api.act(name, params?): name must be a string")?;
        let params = expect_opt_object(args, 1, "api.act: params must be an object")?;
        let opts = expect_opt_object(args, 2, "api.act: opts must be an object")?;
        let mut explicit_rev: Option<u64> = None;
        for (key, value) in &opts {
            match key.as_str() {
                "expected_revision" => {
                    if !value.is_null() {
                        explicit_rev = Some(value.as_u64().ok_or_else(|| {
                            HostError::Runtime(
                                "api.act: opts.expected_revision must be a non-negative integer"
                                    .into(),
                            )
                        })?);
                    }
                }
                other => {
                    return Err(HostError::Runtime(format!(
                        "api.act: unknown option '{other}'"
                    )));
                }
            }
        }
        let opens_new = matches!(name, "project.new" | "project.open");
        if opens_new && self.calls.active_turn().is_some() {
            return Err(self.record_host_err(
                "workflow.project_reset_refused",
                "An active workflow is already running on the open project; project.new and project.open are refused so earlier stages are not wiped. Continue editing the active project.",
            ));
        }
        let expected_rev = if let Some(r) = explicit_rev {
            Some(r)
        } else if !opens_new && catalog::entry(name).is_some_and(|e| e.revision) {
            Some(match self.revision {
                Some(r) => r,
                None => self.fetch_initial_revision()?,
            })
        } else {
            None
        };

        let mut req = Map::new();
        if !opens_new && let Some(p) = &self.project {
            req.insert("project".into(), json!(p));
        }
        req.insert("name".into(), json!(name));
        req.insert("params".into(), Value::Object(params));
        if let Some(rev) = expected_rev {
            req.insert("expected_revision".into(), json!(rev));
        }
        let reply = tools::dispatch(self.calls, ACT, Value::Object(req))
            .unwrap_or_else(|| desk::failure("script.runtime", "act verb unavailable".into()));
        let result = self.reply_to_result(&reply, !opens_new, !opens_new)?;
        if opens_new && self.explicit_project.is_none() {
            // Switch tracked target to the newly opened project and close any
            // open turn belonging to the previous project.
            self.close_turn();
            if let Some(handle) = result.get("project").and_then(Value::as_str) {
                self.project = Some(handle.to_owned());
            }
            self.revision = result.get("revision").and_then(Value::as_u64);
        }
        Ok(result)
    }

    fn handle_find(&mut self, args: &[Value]) -> Result<Value, HostError> {
        self.check_budget()?;
        let text = expect_str_arg(args, 0, "api.find(text, opts?): text must be a string")?;
        let mut req = expect_opt_object(args, 1, "api.find: opts must be an object")?;
        req.insert("text".into(), json!(text));
        let reply = tools::dispatch(self.calls, FIND, Value::Object(req))
            .unwrap_or_else(|| desk::failure("script.runtime", "find verb unavailable".into()));
        self.reply_to_result(&reply, false, false)
    }

    fn handle_describe(&mut self, args: &[Value]) -> Result<Value, HostError> {
        self.check_budget()?;
        let name = expect_str_arg(args, 0, "api.describe(name, opts?): name must be a string")?;
        let mut req = expect_opt_object(args, 1, "api.describe: opts must be an object")?;
        req.insert("name".into(), json!(name));
        let reply = tools::dispatch(self.calls, DESCRIBE, Value::Object(req))
            .unwrap_or_else(|| desk::failure("script.runtime", "describe verb unavailable".into()));
        self.reply_to_result(&reply, false, false)
    }

    fn handle_show(&mut self, args: &[Value]) -> Result<Value, HostError> {
        self.check_budget()?;
        let name = expect_str_arg(args, 0, "api.show(name, params?): name must be a string")?;
        let params = expect_opt_object(args, 1, "api.show: params must be an object")?;
        let req = json!({"name": name, "params": params});
        let reply = tools::dispatch(self.calls, SHOW, req)
            .unwrap_or_else(|| desk::failure("script.runtime", "show verb unavailable".into()));
        self.reply_to_result(&reply, false, false)
    }

    fn handle_log(&mut self, args: &[Value]) -> Value {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            return Value::Null;
        }
        let mut line = String::new();
        for (idx, val) in args.iter().enumerate() {
            if idx > 0 {
                line.push(' ');
            }
            match val {
                Value::String(s) => line.push_str(s),
                other => {
                    if let Ok(encoded) = serde_json::to_string(other) {
                        line.push_str(&encoded);
                    }
                }
            }
            if line.len() > MAX_LOG_BYTES {
                break;
            }
        }
        self.logs.push(truncate_utf8(&line, MAX_LOG_BYTES));
        Value::Null
    }
}

fn expect_str_arg<'a>(args: &'a [Value], index: usize, msg: &str) -> Result<&'a str, HostError> {
    args.get(index)
        .and_then(Value::as_str)
        .ok_or_else(|| HostError::Runtime(msg.to_owned()))
}

fn expect_opt_object(
    args: &[Value],
    index: usize,
    msg: &str,
) -> Result<Map<String, Value>, HostError> {
    match args.get(index) {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(HostError::Runtime(msg.to_owned())),
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    const ELLIPSIS: &str = "…";
    let cap = max_bytes.saturating_sub(ELLIPSIS.len());
    let mut end = cap.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + ELLIPSIS.len());
    out.push_str(&s[..end]);
    out.push_str(ELLIPSIS);
    out
}

/// Runs the `script` verb over `calls` and returns the standard transport
/// envelope (`{"ok": true, "result": ...}` or `{"ok": false, "error": ...}`).
pub fn run(calls: &mut dyn Calls, args: ScriptArgs) -> Value {
    run_with_limits(calls, args, SCRIPT_EVAL_FUEL, MAX_OUTPUT_BYTES)
}

fn failure_with_state(
    code: &str,
    message: String,
    project: Option<&str>,
    revision: Option<u64>,
    calls: usize,
    logs: &[String],
) -> Value {
    let mut err = desk::failure(code, message);
    if let Some(obj) = err.get_mut("error").and_then(Value::as_object_mut) {
        if let Some(p) = project {
            obj.insert("project".into(), json!(p));
        }
        obj.insert("revision".into(), revision.map_or(Value::Null, Value::from));
        obj.insert("calls".into(), json!(calls));
        obj.insert("logs".into(), json!(logs));
    }
    err
}

fn run_with_limits(
    calls: &mut dyn Calls,
    args: ScriptArgs,
    eval_fuel: u64,
    max_output_bytes: usize,
) -> Value {
    if args.code.len() > MAX_SCRIPT_BYTES {
        return failure_with_state(
            "script.budget",
            format!(
                "script is {} bytes; at most {MAX_SCRIPT_BYTES}",
                args.code.len()
            ),
            args.project.as_deref(),
            None,
            0,
            &[],
        );
    }

    let code = args.code.clone();
    let input = args.input.clone();
    let cancel_token = sparksmith_generators::cancel::current();
    let mut bridge = Bridge::new(calls, &args);

    let eval_result: Result<EvalOutcome, ScriptError> = std::thread::scope(|scope| {
        let (req_tx, req_rx) = mpsc::sync_channel::<HostCallReq>(1);
        let worker = scope.spawn(move || -> Result<EvalOutcome, ScriptError> {
            let mut sandbox = Sandbox::new(Limits::workflow())?;
            let compile_fuel = sandbox.compile_body_slot(0, &code, SCRIPT_COMPILE_FUEL)?;
            let host: Box<dyn HostApi> = Box::new(ChannelHost { req_tx });
            let mut outcome = sandbox.call_slot_cancellable(
                0,
                API_METHODS,
                input.as_ref(),
                host,
                eval_fuel,
                || cancel_token.as_ref().is_some_and(|c| c.is_set()),
            )?;
            outcome.fuel_used = outcome.fuel_used.saturating_add(compile_fuel);
            Ok(outcome)
        });

        while let Ok(req) = req_rx.recv() {
            let resp = bridge.handle(&req.method, &req.args);
            let _ = req.reply_tx.send(resp);
        }

        match worker.join() {
            Ok(res) => res,
            Err(_) => Err(ScriptError::Runtime(
                "script sandbox worker exited unexpectedly".into(),
            )),
        }
    });

    // Always close any synthetic undo turn opened for this script.
    bridge.close_turn();

    let err_with_state = |code: &str, message: String, b: &Bridge<'_>| -> Value {
        failure_with_state(
            code,
            message,
            b.project.as_deref(),
            b.revision,
            b.calls_used,
            &b.logs,
        )
    };

    let outcome = match eval_result {
        Ok(outcome) => outcome,
        Err(ScriptError::Compile(msg)) => return err_with_state("script.syntax", msg, &bridge),
        Err(ScriptError::Budget(msg)) => {
            if let Some((code, last_msg)) = &bridge.last_host_err
                && code == "script.call_limit"
                && last_msg == &msg
            {
                return err_with_state("script.call_limit", msg, &bridge);
            }
            return err_with_state("script.budget", msg, &bridge);
        }
        Err(ScriptError::Runtime(msg) | ScriptError::Reference(msg)) => {
            if let Some((code, last_msg)) = &bridge.last_host_err
                && last_msg == &msg
                && (code == "script.read_only"
                    || code == "script.call_limit"
                    || code.starts_with("gate.")
                    || code.starts_with("coop.")
                    || code.starts_with("workspace."))
            {
                return err_with_state(code, msg, &bridge);
            }
            return err_with_state("script.runtime", msg, &bridge);
        }
    };

    let value = outcome.value.unwrap_or(Value::Null);
    let serialized_len = serde_json::to_vec(&value)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX);
    if serialized_len > max_output_bytes {
        return err_with_state(
            "script.output_too_large",
            format!("script return value is {serialized_len} bytes; at most {max_output_bytes}"),
            &bridge,
        );
    }

    let mut result = Map::new();
    if let Some(project) = bridge.project {
        result.insert("project".into(), json!(project));
    }
    result.insert("value".into(), value);
    result.insert(
        "revision".into(),
        bridge.revision.map_or(Value::Null, Value::from),
    );
    result.insert("calls".into(), json!(bridge.calls_used));
    result.insert("fuel_used".into(), json!(outcome.fuel_used));
    result.insert("logs".into(), json!(bridge.logs));
    json!({"ok": true, "result": Value::Object(result)})
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DummyCalls;

    impl Calls for DummyCalls {
        fn call(&mut self, _project: Option<&str>, _call: Call) -> Value {
            json!({"ok": false, "error": {"code": "unused", "message": "unused"}})
        }
        fn catalog(&mut self, _call: Call) -> Value {
            json!({"ok": false, "error": {"code": "unused", "message": "unused"}})
        }
        fn open(&mut self, _call: Call) -> Value {
            json!({"ok": false, "error": {"code": "unused", "message": "unused"}})
        }
        fn is_live(&self) -> bool {
            false
        }
    }

    #[test]
    fn output_size_cap_returns_output_too_large() {
        let mut calls = DummyCalls;
        let reply = run_with_limits(
            &mut calls,
            ScriptArgs {
                project: None,
                code: r#"return "x".repeat(512);"#.into(),
                input: None,
                read_only: true,
                dry_run: false,
            },
            SCRIPT_EVAL_FUEL,
            256,
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "script.output_too_large", "{reply}");
    }

    #[test]
    fn oversized_script_source_returns_budget_error() {
        let mut calls = DummyCalls;
        let reply = run(
            &mut calls,
            ScriptArgs {
                project: None,
                code: " ".repeat(MAX_SCRIPT_BYTES + 1),
                input: None,
                read_only: true,
                dry_run: false,
            },
        );
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "script.budget", "{reply}");
    }

    #[test]
    fn wrapper_breakout_rejected_as_syntax_error() {
        let mut calls = DummyCalls;
        for breakout in [
            "}); (function() { return 1337; ",
            "}); api.query('project.inspect'); (function() {",
            "} return 1; function extra() {",
        ] {
            let reply = run(
                &mut calls,
                ScriptArgs {
                    project: None,
                    code: breakout.into(),
                    input: None,
                    read_only: true,
                    dry_run: false,
                },
            );
            assert_eq!(reply["ok"], false, "breakout must fail: {reply}");
            assert_eq!(
                reply["error"]["code"], "script.syntax",
                "breakout must fail with script.syntax: {reply}"
            );
            assert_eq!(reply["error"]["calls"], 0, "no host calls may run: {reply}");
        }
    }

    #[test]
    fn tight_loop_aborts_promptly_when_cancel_requested() {
        use std::time::{Duration, Instant};

        let cancel = sparksmith_generators::cancel::Cancel::default();
        let trigger = cancel.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            trigger.set();
        });
        let started = Instant::now();
        let reply = cancel.scope(|| {
            let mut calls = DummyCalls;
            // Use a very large fuel cap so the loop can only terminate promptly
            // via fuel-slice cancellation polling, not fuel exhaustion.
            run_with_limits(
                &mut calls,
                ScriptArgs {
                    project: None,
                    code: "while (true) {}".into(),
                    input: None,
                    read_only: true,
                    dry_run: false,
                },
                100_000_000_000,
                MAX_OUTPUT_BYTES,
            )
        });
        let elapsed = started.elapsed();
        let _ = handle.join();
        assert_eq!(reply["ok"], false, "{reply}");
        assert_eq!(reply["error"]["code"], "script.budget", "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("cancelled")),
            "expected cancellation message, got {reply}"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "tight loop cancellation took too long: {elapsed:?}"
        );
    }
}
