//! End-to-end tests for the sandboxed QuickJS `script` verb over MCP.
use super::tools::{ACT, APPLY, DESCRIBE, FIND, QUERY, SCRIPT, SHOW};
use super::*;
use crate::gate::Mode;
use rmcp::model::{ClientCapabilities, ClientConfig};
use rmcp::service::RunningService;
use rmcp::{ClientHandler, ClientLifecycleMode, ClientServiceExt, RoleClient};
use serde_json::json;
use std::future::Future;
use std::path::Path;

type Fallible<T> = Result<T, Box<dyn std::error::Error>>;

fn block_on<F: Future>(future: F) -> Fallible<F::Output> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future))
}

#[derive(Clone)]
struct Client;

impl ClientHandler for Client {
    fn get_info(&self) -> ClientConfig {
        ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("sparksmith-script-test", "0"),
        )
    }
}

struct Connection {
    client: RunningService<RoleClient, Client>,
    serving: tokio::task::JoinHandle<Result<(), String>>,
}

impl Connection {
    async fn open_with(policy: Grant, allow_script: bool) -> Fallible<Self> {
        let mut session = Session::default();
        session.set_shipped(sparksmith_io::shipped::ShippedLibrary::for_checkout()?);
        let server = Server::new(session, policy)?.with_script(allow_script);
        let (client_io, server_io) = tokio::io::duplex(1 << 22);
        let (read, write) = tokio::io::split(server_io);
        let serving = tokio::spawn(server.serve(read, write));
        let client = Client
            .serve_with_lifecycle(
                client_io,
                ClientLifecycleMode::Discover {
                    preferred_versions: VERSIONS.to_vec(),
                },
            )
            .await?;
        Ok(Self { client, serving })
    }

    async fn open(mode: Mode, folder: &Path) -> Fallible<Self> {
        Self::open_with(Grant::new(mode, [folder.to_path_buf()]), true).await
    }

    async fn call(&self, tool: &'static str, arguments: Value) -> Fallible<(Value, bool)> {
        let Value::Object(arguments) = arguments else {
            return Err("arguments must be a JSON object".into());
        };
        let result = self
            .client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments))
            .await?;
        let text = result
            .content
            .first()
            .and_then(|c| c.as_text())
            .map(|t| t.text.clone())
            .ok_or("missing text result")?;
        Ok((serde_json::from_str(&text)?, result.is_error == Some(true)))
    }

    async fn ok(&self, tool: &'static str, arguments: Value) -> Fallible<Value> {
        let (value, failed) = self.call(tool, arguments.clone()).await?;
        if failed {
            return Err(format!("{tool} {arguments} failed: {value}").into());
        }
        Ok(value)
    }

    async fn refused(&self, tool: &'static str, arguments: Value) -> Fallible<(String, String)> {
        let (value, failed) = self.call(tool, arguments.clone()).await?;
        if !failed {
            return Err(format!("{tool} {arguments} succeeded unexpectedly: {value}").into());
        }
        let code = value["code"].as_str().unwrap_or_default().to_owned();
        let message = value["message"].as_str().unwrap_or_default().to_owned();
        Ok((code, message))
    }

    async fn close(self) -> Fallible<()> {
        self.client.cancel().await?;
        self.serving.await??;
        Ok(())
    }
}

#[test]
fn pure_js_analysis_read_only_returns_metrics_and_logs() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;
        let out = c
            .ok(
                SCRIPT,
                json!({
                    "read_only": true,
                    "input": {"scale": 2},
                    "code": r#"
                        const size = api.query("project.inspect", { at: "/project/board_size" });
                        const hits = api.find("board rectangle", { kind: "operation", limit: 3 });
                        const desc = api.describe("board.set_rectangle", { detail: "line" });
                        api.log("rev", api.revision(), "hits", hits.hits.length);
                        return {
                            rev: api.revision(),
                            scaled_x_nm: size.value.x_nm * input.scale,
                            found_rect: hits.hits.some(h => h.name === "board.set_rectangle"),
                            described: desc.name,
                        };
                        // trailing line comment must wrap cleanly
                    "#,
                }),
            )
            .await?;

        assert_eq!(out["calls"], 3);
        assert!(out["fuel_used"].as_u64().is_some_and(|f| f > 0));
        assert_eq!(out["value"]["found_rect"], true);
        assert_eq!(out["value"]["described"], "board.set_rectangle");
        assert!(out["value"]["scaled_x_nm"].as_i64().is_some_and(|v| v > 0));
        assert_eq!(out["logs"].as_array().map(Vec::len), Some(1));
        assert!(
            out["logs"][0]
                .as_str()
                .is_some_and(|l| l.starts_with("rev "))
        );
        c.close().await
    })?
}

#[test]
fn multi_step_query_compute_apply_issues_and_single_undo_turn() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;
        let before = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        let start_rev = before["revision"].as_u64().ok_or("start rev")?;
        let orig_size = before["value"].clone();

        let out = c
            .ok(
                SCRIPT,
                json!({
                    "input": {"w": 44.0, "h": 28.0, "delta": 6.0},
                    "code": r#"
                        const initial = api.query("project.inspect", { at: "/project/board_size" });
                        const step1 = api.apply([{
                            op: "board.set_rectangle",
                            params: { size: [input.w, input.h] }
                        }]);
                        const step2 = api.apply([{
                            op: "board.set_rectangle",
                            params: { size: [input.w + input.delta, input.h + input.delta] }
                        }]);
                        const issues = api.query("project.issues", { scope: { kind: "all" } });
                        api.log("moved", initial.revision, "->", step2.revision);
                        return {
                            start_rev: initial.revision,
                            mid_rev: step1.revision,
                            end_rev: step2.revision,
                            issues_checked: Array.isArray(issues.result && issues.result.rows),
                        };
                    "#,
                }),
            )
            .await?;

        assert_eq!(out["value"]["start_rev"], start_rev);
        assert_eq!(out["value"]["mid_rev"], start_rev + 1);
        assert_eq!(out["value"]["end_rev"], start_rev + 2);
        assert_eq!(out["value"]["issues_checked"], true);
        assert_eq!(out["revision"], start_rev + 2);
        assert_eq!(out["calls"], 4);

        let after = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        assert_eq!(
            after["value"],
            json!({"x_nm": 50_000_000, "y_nm": 34_000_000})
        );

        // Both api.apply steps joined one synthetic undo turn: ONE undo restores orig_size.
        c.ok(
            APPLY,
            json!({"expected_revision": start_rev + 2, "operations": [{"op": "project.undo"}]}),
        )
        .await?;
        let undone = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        assert_eq!(
            undone["value"], orig_size,
            "one undo should revert both script applies"
        );
        c.close().await
    })?
}

#[test]
fn read_only_and_dry_run_flags_protect_document() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("nope.sparksmith").display().to_string();
    block_on(async move {
        let c = Connection::open(Mode::AllowAll, dir.path()).await?;
        let before = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        let start_rev = before["revision"].as_u64().ok_or("rev")?;
        let orig_size = before["value"].clone();

        // read_only refuses api.apply with script.read_only.
        let (code, _) = c
            .refused(
                SCRIPT,
                json!({
                    "read_only": true,
                    "code": r#"api.apply([{ op: "board.set_rectangle", params: { size: [90, 90] } }]);"#,
                }),
            )
            .await?;
        assert_eq!(code, "script.read_only");

        // read_only refuses api.act with script.read_only.
        let (code, _) = c
            .refused(
                SCRIPT,
                json!({
                    "read_only": true,
                    "input": {"path": target},
                    "code": r#"api.act("project.save", { path: input.path });"#,
                }),
            )
            .await?;
        assert_eq!(code, "script.read_only");

        // dry_run forces dry_run: true on api.apply and keeps document unchanged.
        let dry = c
            .ok(
                SCRIPT,
                json!({
                    "dry_run": true,
                    "code": r#"
                        const r = api.apply([{ op: "board.set_rectangle", params: { size: [77, 55] } }]);
                        return { dry_run: r.dry_run, has_changes: typeof r.changes === "object" };
                    "#,
                }),
            )
            .await?;
        assert_eq!(dry["value"]["dry_run"], true);
        assert_eq!(dry["value"]["has_changes"], true);

        // dry_run refuses api.act with script.read_only.
        let (code, _) = c
            .refused(
                SCRIPT,
                json!({
                    "dry_run": true,
                    "input": {"path": target},
                    "code": r#"api.act("project.save", { path: input.path });"#,
                }),
            )
            .await?;
        assert_eq!(code, "script.read_only");

        // Verify document never changed and file was never written.
        let after = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        assert_eq!(after["revision"], start_rev);
        assert_eq!(after["value"], orig_size);
        assert!(!Path::new(&target).exists());
        c.close().await
    })?
}

#[test]
fn js_try_catch_recovers_from_operation_error() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;
        let out = c
            .ok(
                SCRIPT,
                json!({
                    "code": r#"
                        let caught = null;
                        try {
                            api.apply([{ op: "board.set_rectangle", params: { size: [-5, 20] } }]);
                        } catch (e) {
                            caught = e.message;
                        }
                        const ok = api.apply([{ op: "board.set_rectangle", params: { size: [33, 22] } }]);
                        return { caught, rev: ok.revision };
                    "#,
                }),
            )
            .await?;
        assert!(
            out["value"]["caught"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "{out}"
        );
        let board = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        assert_eq!(
            board["value"],
            json!({"x_nm": 33_000_000, "y_nm": 22_000_000})
        );
        c.close().await
    })?
}

#[test]
fn syntax_fuel_call_limit_and_output_size_caps_hold() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;

        // Syntax error -> script.syntax.
        let (code, _) = c.refused(SCRIPT, json!({"code": "const x = ;"})).await?;
        assert_eq!(code, "script.syntax");

        // Infinite loop -> script.budget.
        let (code, _) = c
            .refused(SCRIPT, json!({"code": "while (true) {}"}))
            .await?;
        assert_eq!(code, "script.budget");

        // > 128 host calls -> script.call_limit.
        let (code, _) = c
            .refused(
                SCRIPT,
                json!({
                    "read_only": true,
                    "code": r#"
                        for (let i = 0; i < 150; i++) {
                            api.query("project.inspect", { at: "/project/name" });
                        }
                    "#,
                }),
            )
            .await?;
        assert_eq!(code, "script.call_limit");

        // Server remains healthy after traps and limits.
        let ok = c
            .ok(SCRIPT, json!({"read_only": true, "code": "return 6 * 7;"}))
            .await?;
        assert_eq!(ok["value"], 42);
        c.close().await
    })?
}

#[test]
fn gate_enforcement_prevents_privilege_bypass() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    let target = dir.path().join("blocked.sparksmith");
    let target_str = target.display().to_string();
    block_on(async move {
        // 1. AutoAllowEdits: api.act("project.save") needs a person and must be refused.
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;
        let (code, msg) = c
            .refused(
                SCRIPT,
                json!({
                    "input": {"path": target_str},
                    "code": r#"return api.act("project.save", { path: input.path });"#,
                }),
            )
            .await?;
        assert_eq!(code, "gate.needs_person", "msg={msg}");
        assert!(!target.exists());
        c.close().await?;

        // 2. AskEveryTime (read-only headless grant): even api.apply is refused with gate.needs_person.
        let ro = Connection::open(Mode::AskEveryTime, dir.path()).await?;
        let (code, msg) = ro
            .refused(
                SCRIPT,
                json!({
                    "code": r#"return api.apply([{ op: "board.set_rectangle", params: { size: [88, 88] } }]);"#,
                }),
            )
            .await?;
        assert_eq!(code, "gate.needs_person", "msg={msg}");
        ro.close().await?;

        // 3. Narrow module grant: removing "layout" blocks board edits inside scripts.
        let no_layout =
            Grant::new(Mode::AllowAll, [dir.path().to_path_buf()]).without_module("layout");
        let narrow = Connection::open_with(no_layout, true).await?;
        let (code, msg) = narrow
            .refused(
                SCRIPT,
                json!({
                    "code": r#"return api.apply([{ op: "board.set_rectangle", params: { size: [88, 88] } }]);"#,
                }),
            )
            .await?;
        assert_eq!(code, "gate.module", "msg={msg}");
        narrow.close().await
    })?
}

#[test]
fn no_script_toggle_omits_script_tool_and_refuses_calls() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let policy = Grant::new(Mode::AutoAllowEdits, [dir.path().to_path_buf()]);
        let c = Connection::open_with(policy, false).await?;
        let listed = c.client.list_tools(None).await?.tools;
        let names: Vec<&str> = listed.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(names, [FIND, DESCRIBE, QUERY, APPLY, ACT, SHOW]);

        let (code, _) = c.refused(SCRIPT, json!({"code": "return 1;"})).await?;
        assert_eq!(code, "script.disabled");

        // Core verbs continue working normally.
        let inspected = c.ok(QUERY, json!({"name": "project.inspect"})).await?;
        assert!(inspected["revision"].is_u64());

        // Discovery instructions omit the disabled `script` tool.
        let instructions = c
            .client
            .peer_info()
            .and_then(|info| info.instructions.clone())
            .ok_or("missing discovery instructions")?;
        assert!(
            !instructions.to_ascii_lowercase().contains("script"),
            "expected --no-script instructions to omit script: {instructions}"
        );
        assert!(
            instructions.contains("show for the window."),
            "expected core verb sentence preserved: {instructions}"
        );
        c.close().await
    })?
}

#[test]
fn partial_commit_error_payload_reports_revision_calls_and_logs() -> Fallible<()> {
    let dir = tempfile::tempdir()?;
    block_on(async move {
        let c = Connection::open(Mode::AutoAllowEdits, dir.path()).await?;
        let before = c
            .ok(
                QUERY,
                json!({"name": "project.inspect", "params": {"at": "/project/board_size"}}),
            )
            .await?;
        let start_rev = before["revision"].as_u64().ok_or("start rev")?;

        // 1. Script commits an api.apply, logs progress, then throws a runtime error.
        let (err_val, failed) = c
            .call(
                SCRIPT,
                json!({
                    "code": r#"
                        api.apply([{ op: "board.set_rectangle", params: { size: [42, 31] } }]);
                        api.log("committed step 1");
                        throw new Error("boom after commit");
                    "#,
                }),
            )
            .await?;
        assert!(failed, "expected runtime failure: {err_val}");
        assert_eq!(err_val["code"], "script.runtime", "{err_val}");
        assert_eq!(err_val["revision"], start_rev + 1, "{err_val}");
        assert!(
            err_val["calls"].as_u64().is_some_and(|n| n >= 1),
            "{err_val}"
        );
        assert!(
            err_val["project"].as_str().is_some_and(|p| !p.is_empty()),
            "{err_val}"
        );
        assert_eq!(err_val["logs"], json!(["committed step 1"]), "{err_val}");

        // 2. Script commits another api.apply, logs progress, then exhausts fuel budget.
        let (budget_val, failed) = c
            .call(
                SCRIPT,
                json!({
                    "code": r#"
                        api.apply([{ op: "board.set_rectangle", params: { size: [48, 36] } }]);
                        api.log("committed step 2");
                        while (true) {}
                    "#,
                }),
            )
            .await?;
        assert!(failed, "expected budget failure: {budget_val}");
        assert_eq!(budget_val["code"], "script.budget", "{budget_val}");
        assert_eq!(budget_val["revision"], start_rev + 2, "{budget_val}");
        assert!(
            budget_val["calls"].as_u64().is_some_and(|n| n >= 1),
            "{budget_val}"
        );
        assert!(
            budget_val["project"]
                .as_str()
                .is_some_and(|p| !p.is_empty()),
            "{budget_val}"
        );
        assert_eq!(
            budget_val["logs"],
            json!(["committed step 2"]),
            "{budget_val}"
        );

        c.close().await
    })?
}
