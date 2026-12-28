//! `render FILE.sparksmith --out OUT.png [--mode 3d|layout|floorplan|copper-xray|schematic] [--sheet NAME|INDEX|ID] [--camera iso|top|bottom] [--width N] [--height N]`
//! and the headless `WindowHost` powering `view.render_snapshot` under `sparksmith stdio`.
use crate::{Result, open, print};
use serde_json::json;
use sparksmith_automation::view::{
    self, Context, OpenParams, SnapshotParams, SnapshotReply, WindowHost,
};
use sparksmith_core::Engine;
use sparksmith_core::diagnostics::ObjectRef;
use sparksmith_solidcraft::snapshot::{
    self, SnapshotCamera as RenderCamera, SnapshotMode as RenderMode,
};
use std::path::PathBuf;

pub const USAGE: &str = "render FILE.sparksmith --out OUT.png [--mode 3d|layout|floorplan|copper-xray|schematic] [--sheet NAME|INDEX|ID] [--camera iso|top|bottom] [--width 1200] [--height 800]
                                   render an offscreen PNG snapshot of the board or a schematic sheet natively without a display server";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CliRenderMode {
    Pcb(RenderMode),
    Schematic,
}

#[derive(Debug, PartialEq, Eq)]
struct RenderOptions {
    source: String,
    out: PathBuf,
    mode: CliRenderMode,
    camera: RenderCamera,
    sheet: Option<String>,
    width: u32,
    height: u32,
}

impl RenderOptions {
    fn parse(args: &[String]) -> Result<Self> {
        let mut source: Option<String> = None;
        let mut out: Option<PathBuf> = None;
        let mut mode: Option<CliRenderMode> = None;
        let mut camera: Option<RenderCamera> = None;
        let mut sheet: Option<String> = None;
        let mut width: u32 = 1200;
        let mut height: u32 = 800;

        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            let mut value = |flag: &str| {
                iter.next()
                    .ok_or_else(|| format!("render: {flag} requires a value"))
            };
            match arg.as_str() {
                "--out" | "-o" => out = Some(PathBuf::from(value("--out")?)),
                "--mode" => {
                    mode = Some(match value("--mode")?.as_str() {
                        "3d" => CliRenderMode::Pcb(RenderMode::ThreeD),
                        "layout" => CliRenderMode::Pcb(RenderMode::Layout),
                        "floorplan" => CliRenderMode::Pcb(RenderMode::Floorplan),
                        "copper-xray" | "copper_xray" => CliRenderMode::Pcb(RenderMode::CopperXray),
                        "schematic" => CliRenderMode::Schematic,
                        other => {
                            return Err(format!(
                                "render: unknown --mode '{other}' (expected 3d, layout, floorplan, copper-xray, or schematic)"
                            )
                            .into());
                        }
                    });
                }
                "--sheet" => sheet = Some(value("--sheet")?.clone()),
                "--camera" => {
                    camera = Some(match value("--camera")?.as_str() {
                        "iso" => RenderCamera::Iso,
                        "top" => RenderCamera::Top,
                        "bottom" => RenderCamera::Bottom,
                        other => {
                            return Err(format!(
                                "render: unknown --camera '{other}' (expected iso, top, or bottom)"
                            )
                            .into());
                        }
                    });
                }
                "--width" => {
                    let raw = value("--width")?;
                    width = raw
                        .parse::<u32>()
                        .map_err(|_| format!("render: invalid --width '{raw}'"))?;
                }
                "--height" => {
                    let raw = value("--height")?;
                    height = raw
                        .parse::<u32>()
                        .map_err(|_| format!("render: invalid --height '{raw}'"))?;
                }
                other if other.starts_with('-') => {
                    return Err(format!("render: unknown flag '{other}'\n  {USAGE}").into());
                }
                pos if source.is_none() => source = Some(pos.to_owned()),
                other => {
                    return Err(format!(
                        "render: unexpected positional argument '{other}'\n  {USAGE}"
                    )
                    .into());
                }
            }
        }

        let source = source.ok_or_else(|| format!("render: missing FILE.sparksmith\n  {USAGE}"))?;
        let out = out.ok_or_else(|| format!("render: missing --out OUT.png\n  {USAGE}"))?;
        let mode = match (mode, &sheet) {
            (Some(m), _) => m,
            (None, Some(_)) => CliRenderMode::Schematic,
            (None, None) => CliRenderMode::Pcb(RenderMode::ThreeD),
        };
        if sheet.is_some() && mode != CliRenderMode::Schematic {
            return Err("render: --sheet is only valid with --mode schematic".into());
        }
        let camera = camera.unwrap_or(match mode {
            CliRenderMode::Pcb(RenderMode::ThreeD) => RenderCamera::Iso,
            CliRenderMode::Pcb(
                RenderMode::Layout | RenderMode::Floorplan | RenderMode::CopperXray,
            )
            | CliRenderMode::Schematic => RenderCamera::Top,
        });
        Ok(Self {
            source,
            out,
            mode,
            camera,
            sheet,
            width: width.clamp(snapshot::MIN_PX, snapshot::MAX_PX),
            height: height.clamp(snapshot::MIN_PX, snapshot::MAX_PX),
        })
    }
}

pub fn run(args: &[String]) -> Result<()> {
    let opts = RenderOptions::parse(args)?;
    let session = open(Some(&opts.source))?;
    if let Some(parent) = opts.out.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    match opts.mode {
        CliRenderMode::Schematic => {
            let rendered = snapshot::render_schematic_snapshot(
                session.engine().project(),
                opts.sheet.as_deref(),
                opts.width,
                opts.height,
            )?;
            std::fs::write(&opts.out, &rendered.png)?;
            print(&json!({
                "path": opts.out,
                "mode": "schematic",
                "sheet_name": rendered.sheet_name,
                "sheet_index": rendered.sheet_index,
                "sheet_count": rendered.sheet_count,
                "width_px": opts.width,
                "height_px": opts.height,
                "bytes": rendered.png.len(),
            }))
        }
        CliRenderMode::Pcb(pcb_mode) => {
            let png = snapshot::render_project_png(
                session.engine().project(),
                pcb_mode,
                opts.camera,
                opts.width,
                opts.height,
            )?;
            std::fs::write(&opts.out, &png)?;
            let mode_str = match pcb_mode {
                RenderMode::ThreeD => "3d",
                RenderMode::Layout => "layout",
                RenderMode::Floorplan => "floorplan",
                RenderMode::CopperXray => "copper-xray",
            };
            let camera_str = match opts.camera {
                RenderCamera::Iso => "iso",
                RenderCamera::Top => "top",
                RenderCamera::Bottom => "bottom",
            };
            print(&json!({
                "path": opts.out,
                "mode": mode_str,
                "camera": camera_str,
                "width_px": opts.width,
                "height_px": opts.height,
                "bytes": png.len(),
            }))
        }
    }
}

/// Headless snapshot-only `WindowHost` for `sparksmith stdio` sessions.
///
/// Serves `view.render_snapshot` natively offscreen without a GUI window, while
/// keeping interactive window commands (`view.context`, `view.select`,
/// `view.open`, `assist.offer`, `assist.ask`) returning `host.unavailable`.
pub struct HeadlessRenderHost;

impl WindowHost for HeadlessRenderHost {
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
    ) -> std::result::Result<(), Box<sparksmith_automation::front::Error>> {
        Err(Box::new(sparksmith_automation::gate::refusal(
            "host.unavailable",
            "view.select",
            "headless CLI has no interactive window",
            "Connect to a live Sparksmith window to select objects.",
        )))
    }

    fn open(
        &mut self,
        _engine: &Engine,
        _params: &OpenParams,
    ) -> std::result::Result<Context, Box<sparksmith_automation::front::Error>> {
        Err(Box::new(sparksmith_automation::gate::refusal(
            "host.unavailable",
            "view.open",
            "headless CLI has no interactive window",
            "Connect to a live Sparksmith window to open a view.",
        )))
    }

    fn render_snapshot(
        &mut self,
        engine: &Engine,
        params: &SnapshotParams,
    ) -> std::result::Result<SnapshotReply, Box<sparksmith_automation::front::Error>> {
        let _scope = engine.enter_context();
        view::render_headless_snapshot(engine.project(), params)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_automation::{Caller, Session};

    #[test]
    fn parse_render_cli_arguments() -> Result<()> {
        let args: Vec<String> = [
            "board.sparksmith",
            "--out",
            "/tmp/out.png",
            "--mode",
            "layout",
            "--camera",
            "top",
            "--width",
            "1200",
            "--height",
            "800",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = RenderOptions::parse(&args)?;
        assert_eq!(opts.source, "board.sparksmith");
        assert_eq!(opts.out, PathBuf::from("/tmp/out.png"));
        assert_eq!(opts.mode, CliRenderMode::Pcb(RenderMode::Layout));
        assert_eq!(opts.camera, RenderCamera::Top);
        assert_eq!(opts.sheet, None);
        assert_eq!(opts.width, 1200);
        assert_eq!(opts.height, 800);

        let xray_args: Vec<String> = [
            "board.sparksmith",
            "--out",
            "/tmp/xray.png",
            "--mode",
            "copper-xray",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let xray = RenderOptions::parse(&xray_args)?;
        assert_eq!(xray.mode, CliRenderMode::Pcb(RenderMode::CopperXray));
        assert_eq!(xray.camera, RenderCamera::Top);

        let sch_args: Vec<String> = [
            "board.sparksmith",
            "--out",
            "/tmp/sheet2.png",
            "--mode",
            "schematic",
            "--sheet",
            "Power",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let sch = RenderOptions::parse(&sch_args)?;
        assert_eq!(sch.mode, CliRenderMode::Schematic);
        assert_eq!(sch.sheet.as_deref(), Some("Power"));
        Ok(())
    }

    #[test]
    fn headless_stdio_serves_render_snapshot_and_keeps_view_context_unavailable() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut session = Session::new(Engine::demo()?);
        let mut host = HeadlessRenderHost;

        let snap = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "3d",
                    "camera": "iso",
                    "width_px": 256,
                    "height_px": 192
                }
            }),
        );
        assert_eq!(snap["ok"], true, "render_snapshot failed: {snap}");
        assert_eq!(snap["result"]["width_px"], 256);
        assert_eq!(snap["result"]["height_px"], 192);
        assert_eq!(snap["result"]["view"], "pcb:3d");
        let b64 = snap["result"]["png_base64"]
            .as_str()
            .ok_or("missing png_base64")?;
        // Valid PNG magic "\x89PNG\r\n\x1a\n" encodes to "iVBORw0KGgo" in base64.
        assert!(
            b64.starts_with("iVBORw0KGgo"),
            "expected PNG base64 header, got prefix {:?}",
            &b64[..b64.len().min(16)]
        );

        let ctx = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({"command": "view.context", "params": {}}),
        );
        assert_eq!(ctx["ok"], false);
        assert_eq!(ctx["error"]["code"], "host.unavailable");

        let som_snap = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "layout",
                    "som_overlay": true,
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(
            som_snap["ok"], true,
            "som render_snapshot failed: {som_snap}"
        );
        assert!(
            som_snap["result"]["som_legend"]["nets"].is_object(),
            "expected som_legend.nets in reply: {som_snap}"
        );
        assert!(
            som_snap["result"]["som_legend"]["vias"].is_object(),
            "expected som_legend.vias in reply: {som_snap}"
        );

        let xray_snap = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "copper_xray",
                    "width_px": 400,
                    "height_px": 300
                }
            }),
        );
        assert_eq!(
            xray_snap["ok"], true,
            "copper_xray render_snapshot failed: {xray_snap}"
        );
        assert_eq!(xray_snap["result"]["view"], "pcb:copper_xray");
        let xray_b64 = xray_snap["result"]["png_base64"]
            .as_str()
            .ok_or("missing copper_xray png_base64")?;
        assert!(
            xray_b64.starts_with("iVBORw0KGgo"),
            "expected PNG base64 header for copper_xray"
        );
        Ok(())
    }

    #[test]
    fn headless_schematic_snapshot_differs_from_3d_pcb_render() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut session = Session::new(Engine::demo()?);
        let mut host = HeadlessRenderHost;

        let sch = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "schematic",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(sch["ok"], true, "schematic snapshot failed: {sch}");
        assert_eq!(sch["result"]["view"], "schematic");
        assert_eq!(sch["result"]["sheet_name"], "Sheet 1");
        assert_eq!(sch["result"]["sheet_index"], 1);
        assert_eq!(sch["result"]["sheet_count"], 1);
        let sch_b64 = sch["result"]["png_base64"]
            .as_str()
            .ok_or("missing schematic png_base64")?;
        assert!(sch_b64.starts_with("iVBORw0KGgo"));

        let pcb_3d = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "mode": "3d",
                    "camera": "iso",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(pcb_3d["ok"], true, "3d snapshot failed: {pcb_3d}");
        assert_eq!(pcb_3d["result"]["view"], "pcb:3d");
        let pcb_3d_b64 = pcb_3d["result"]["png_base64"]
            .as_str()
            .ok_or("missing 3d png_base64")?;

        assert_ne!(
            sch_b64, pcb_3d_b64,
            "schematic snapshot returned the 3D PCB render labelled as schematic!"
        );
        let expected_sch_b64 =
            snapshot::render_schematic_png_base64(session.engine().project(), 320, 240)?;
        assert_eq!(
            sch_b64, expected_sch_b64,
            "CLI schematic snapshot must match canonical 2D schematic renderer"
        );

        // Also verify `workspace: "pcb"` with omitted `mode` renders Layout (not 3D Iso).
        let pcb_default = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "pcb",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(
            pcb_default["ok"], true,
            "default pcb snapshot failed: {pcb_default}"
        );
        assert_eq!(pcb_default["result"]["view"], "pcb:layout");
        let pcb_default_b64 = pcb_default["result"]["png_base64"]
            .as_str()
            .ok_or("missing default pcb png_base64")?;
        assert_ne!(
            pcb_default_b64, pcb_3d_b64,
            "default pcb snapshot labelled pcb:layout must not render 3D iso!"
        );
        Ok(())
    }

    #[test]
    fn headless_stdio_schematic_snapshot_selects_multi_sheet_and_rejects_unknown() -> Result<()> {
        let _context = sparksmith_core::library::standards::Context::fixture()?.enter();
        let mut engine = Engine::demo()?;
        engine.apply(
            engine.revision(),
            sparksmith_core::Operation::Schematic(
                sparksmith_core::schematic::SchematicCommand::AddSheet {
                    name: Some("Power".into()),
                    paper: None,
                    orientation: None,
                },
            ),
        )?;
        let mut session = Session::new(engine);
        let mut host = HeadlessRenderHost;

        let p1 = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "schematic",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(p1["ok"], true, "default sheet 1 failed: {p1}");
        assert_eq!(p1["result"]["sheet_name"], "Sheet 1");
        assert_eq!(p1["result"]["sheet_index"], 1);
        assert_eq!(p1["result"]["sheet_count"], 2);

        let by_name = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "schematic",
                    "sheet": "Power",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(by_name["ok"], true, "sheet by name failed: {by_name}");
        assert_eq!(by_name["result"]["sheet_name"], "Power");
        assert_eq!(by_name["result"]["sheet_index"], 2);
        assert_eq!(by_name["result"]["sheet_count"], 2);
        assert_ne!(p1["result"]["png_base64"], by_name["result"]["png_base64"]);

        let by_idx = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "schematic",
                    "sheet": "2",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(by_idx["ok"], true, "sheet by index failed: {by_idx}");
        assert_eq!(by_idx["result"]["sheet_name"], "Power");
        assert_eq!(by_idx["result"]["sheet_index"], 2);
        assert_eq!(
            by_idx["result"]["png_base64"],
            by_name["result"]["png_base64"]
        );

        let bad = session.respond_with_window(
            Caller::Operator,
            Some(&mut host),
            json!({
                "command": "view.render_snapshot",
                "params": {
                    "workspace": "schematic",
                    "sheet": "Nope",
                    "width_px": 320,
                    "height_px": 240
                }
            }),
        );
        assert_eq!(bad["ok"], false, "unknown sheet must fail: {bad}");
        assert_eq!(bad["error"]["code"], "view.unknown_object");
        Ok(())
    }
}
