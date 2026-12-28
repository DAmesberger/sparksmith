//! Headless offscreen `WindowHost` for `sparksmith-agent-bench`.
//!
//! Delegates `view.render_snapshot` to the canonical pure-Rust renderer
//! [`sparksmith_automation::view::render_headless_snapshot`], shared with the
//! CLI `stdio` host and the desktop app's offscreen 2D schematic / copper X-ray
//! / SoM paths.
//!
//! All window-only actions (`view.context`, `view.select`, `view.open`,
//! `assist.offer`, `assist.ask`) continue to return `host.unavailable` because
//! `has_window()` returns `false`, preserving existing headless semantics.
use sparksmith_automation::front::Error as FrontError;
use sparksmith_automation::view::{
    self, Context, OpenParams, SnapshotParams, SnapshotReply, WindowHost,
};
use sparksmith_core::diagnostics::ObjectRef;
use sparksmith_core::{Engine, Project};

/// Headless snapshot-only `WindowHost` wired into `agent-bench` sessions.
#[derive(Clone, Copy, Debug, Default)]
pub struct BenchSnapshotHost;

impl BenchSnapshotHost {
    /// Render a `view.render_snapshot` request offscreen for `project`.
    pub fn render_headless_snapshot(
        project: &Project,
        params: &SnapshotParams,
    ) -> std::result::Result<SnapshotReply, Box<FrontError>> {
        view::render_headless_snapshot(project, params)
    }
}

impl WindowHost for BenchSnapshotHost {
    fn has_window(&self) -> bool {
        false
    }

    fn busy(&self) -> Option<String> {
        None
    }

    fn context(&self, engine: &Engine) -> Context {
        Context {
            revision: engine.revision(),
            workspace: view::Workspace::Pcb,
            view: None,
            sheet: None,
            selection: Vec::new(),
        }
    }

    fn select(
        &mut self,
        _engine: &Engine,
        _objects: &[ObjectRef],
    ) -> std::result::Result<(), Box<FrontError>> {
        Err(view::unavailable("view.select"))
    }

    fn open(
        &mut self,
        _engine: &Engine,
        _params: &OpenParams,
    ) -> std::result::Result<Context, Box<FrontError>> {
        Err(view::unavailable("view.open"))
    }

    fn render_snapshot(
        &mut self,
        engine: &Engine,
        params: &SnapshotParams,
    ) -> std::result::Result<SnapshotReply, Box<FrontError>> {
        let _scope = engine.enter_context();
        Self::render_headless_snapshot(engine.project(), params)
    }
}

/// Render a `view.render_snapshot` request offscreen for `project`.
#[allow(dead_code)]
pub fn render_headless_snapshot(
    project: &Project,
    params: &SnapshotParams,
) -> std::result::Result<SnapshotReply, Box<FrontError>> {
    BenchSnapshotHost::render_headless_snapshot(project, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use serde_json::{Value, json};
    use sparksmith_assist::desk::{Desk, call_on, verb_on};
    use sparksmith_automation::front::NoOne;
    use sparksmith_automation::{Grant, Mode, Session};
    use std::path::PathBuf;

    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

    fn decode_and_verify_png(
        reply: &Value,
        expected_view: &str,
        expected_w: u32,
        expected_h: u32,
    ) -> crate::Result<Vec<u8>> {
        assert_eq!(reply["ok"], true, "view.render_snapshot failed: {reply}");
        assert_eq!(reply["result"]["view"], expected_view);
        assert_eq!(reply["result"]["width_px"], expected_w);
        assert_eq!(reply["result"]["height_px"], expected_h);
        let b64 = reply["result"]["png_base64"]
            .as_str()
            .ok_or("missing png_base64 in reply")?;
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64)?;
        assert!(
            bytes.starts_with(PNG_MAGIC),
            "decoded PNG for {expected_view} missing PNG magic header"
        );
        assert!(
            bytes.len() > 256,
            "decoded PNG for {expected_view} unexpectedly tiny ({} bytes)",
            bytes.len()
        );
        let decoder = png::Decoder::new(std::io::Cursor::new(&bytes));
        let reader = decoder.read_info()?;
        assert_eq!(reader.info().width, expected_w);
        assert_eq!(reader.info().height, expected_h);
        Ok(bytes)
    }

    fn test_session_and_grant() -> crate::Result<(Session, Grant)> {
        let defaults = sparksmith_io::new_project::shipped()?;
        let mut engine = Engine::from_file_with(
            sparksmith_io::read_project(
                &PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("../../tests/agent-tasks/two-header/start.sparksmith"),
            )?,
            &defaults.presets.glass_dk,
        )?;
        engine.set_context(sparksmith_io::standards::shipped_context()?);
        let session = Session::fixture(engine);
        let mut grant = Grant::local_agent(Vec::<PathBuf>::new());
        grant.mode = Mode::AllowAll;
        Ok((session, grant))
    }

    #[test]
    fn bench_snapshot_host_renders_all_headless_modes_as_valid_png() -> crate::Result<()> {
        let (mut session, grant) = test_session_and_grant()?;
        let mut host = BenchSnapshotHost;

        let cases = [
            (
                json!({"workspace": "pcb", "mode": "copper_xray", "width_px": 400, "height_px": 300}),
                "pcb:copper_xray",
                400,
                300,
            ),
            (
                json!({"workspace": "pcb", "mode": "layout", "width_px": 360, "height_px": 240}),
                "pcb:layout",
                360,
                240,
            ),
            (
                json!({"workspace": "pcb", "mode": "floorplan", "width_px": 320, "height_px": 240}),
                "pcb:floorplan",
                320,
                240,
            ),
            (
                json!({"workspace": "pcb", "mode": "3d", "camera": "iso", "width_px": 320, "height_px": 240}),
                "pcb:3d",
                320,
                240,
            ),
            (
                json!({"workspace": "schematic", "width_px": 480, "height_px": 320}),
                "schematic",
                480,
                320,
            ),
        ];

        for (params, expected_view, w, h) in cases {
            let reply = call_on(
                &mut session,
                &grant,
                None,
                Some(&mut host),
                &mut NoOne,
                "view.render_snapshot",
                params,
            );
            decode_and_verify_png(&reply, expected_view, w, h)?;
        }

        // Also verify `som_overlay` on `layout` returns PNG + structured `som_legend`.
        let som_reply = verb_on(
            &mut session,
            &grant,
            None,
            Some(&mut host),
            &mut NoOne,
            "query",
            json!({
                "name": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "layout",
                    "som_overlay": true,
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        decode_and_verify_png(&som_reply.envelope, "pcb:layout", 320, 240)?;
        assert!(
            som_reply.envelope["result"]["som_legend"]["nets"].is_object(),
            "expected som_legend.nets in layout SoM reply: {}",
            som_reply.envelope
        );
        Ok(())
    }

    #[test]
    fn bench_snapshot_host_preserves_host_unavailable_for_window_only_commands() -> crate::Result<()>
    {
        let (mut session, grant) = test_session_and_grant()?;
        let mut host = BenchSnapshotHost;

        for (entry, params) in [
            ("view.context", json!({})),
            ("view.open", json!({"workspace": "pcb", "view": "layout"})),
            ("view.select", json!({"designators": ["J1"]})),
            (
                "assist.ask",
                json!({
                    "title": "Confirm",
                    "questions": [{
                        "id": "q1",
                        "title": "Proceed?",
                        "type": "single",
                        "options": [
                            {"value": "yes", "title": "Yes"},
                            {"value": "no", "title": "No"}
                        ]
                    }]
                }),
            ),
            (
                "assist.offer",
                json!({"workflow": "build-board", "why": "Run the end-to-end board build workflow."}),
            ),
        ] {
            let reply = call_on(
                &mut session,
                &grant,
                None,
                Some(&mut host),
                &mut NoOne,
                entry,
                params,
            );
            assert_eq!(
                reply["ok"], false,
                "expected {entry} to remain unavailable headless: {reply}"
            );
            assert_eq!(
                reply["error"]["code"], "host.unavailable",
                "expected host.unavailable for {entry}, got: {reply}"
            );
        }
        Ok(())
    }

    #[test]
    fn workflow_live_desk_serves_copper_xray_and_schematic_snapshots() -> crate::Result<()> {
        let (session, grant) = test_session_and_grant()?;
        let mut desk = crate::workflow_live::shared_desk_for_test(std::sync::Arc::new(
            std::sync::Mutex::new(session),
        ));
        let xray = desk.verb(
            &grant,
            None,
            "query",
            json!({
                "name": "view.render_snapshot",
                "params": {"workspace": "pcb", "mode": "copper_xray", "width_px": 320, "height_px": 240}
            }),
        );
        decode_and_verify_png(&xray.envelope, "pcb:copper_xray", 320, 240)?;

        let sch = desk.call(
            &grant,
            None,
            "view.render_snapshot",
            json!({"workspace": "schematic", "width_px": 320, "height_px": 240}),
        );
        decode_and_verify_png(&sch, "schematic", 320, 240)?;

        let ctx = desk.call(&grant, None, "view.context", json!({}));
        assert_eq!(ctx["ok"], false);
        assert_eq!(ctx["error"]["code"], "host.unavailable");
        Ok(())
    }
}
