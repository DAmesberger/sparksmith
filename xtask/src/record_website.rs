//! `cargo xtask record-website`: deterministic native 16:10 (`1600×1000`)
//! website media capture harness for Sparksmith Beta 2.
//!
//! Enforces every hard capture rule:
//! - Exact native 16:10 (`1600×1000`) logical window size — zero center-cropping.
//! - Isolated clean temp config/cache/recovery dirs (signed out, zero `@qa-*`
//!   handles, zero recovery modals, zero Welcome cards, zero OS file pickers).
//! - Pre-seeded 0-error fixtures (ESP32-S31 4-layer devboard enriched with
//!   color-coded floorplan zones & corridors, verified 0 DRC/ERC errors).
//! - Money frame at `t = 0.0s`, tight 6–12s motion, H.264 `yuv420p`, `crf 18`,
//!   30 fps, `-movflags +faststart`, muted MP4 + `.webp` poster.
//! - Dimension, aspect-ratio, codec, and 0-error verification gate.
//! - Automatic 3-column (`t = 0`, `t = mid`, `t = end`) contact sheet PNG.
use crate::{Result, cargo_metadata_target, root};
use serde::Serialize;
use sparksmith_core::issues::IssueScope;
use sparksmith_core::model::floorplan::{AreaMembers, AreaUse, CrossingPolicy};
use sparksmith_core::plan::PlanCommand;
use sparksmith_core::units::{Length, Nm, PointMm, PointNm};
use sparksmith_core::{CopperLayer, Engine, Operation, Query, QueryResult};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Native capture dimensions: exact 16:10 (`1600×1000`), zero edge cropping.
pub(crate) const NATIVE_WIDTH: u32 = 1600;
pub(crate) const NATIVE_HEIGHT: u32 = 1000;
pub(crate) const NATIVE_FPS: u32 = 30;
pub(crate) const ASPECT_NUM: u64 = 16;
pub(crate) const ASPECT_DEN: u64 = 10;

/// Contact-sheet tile dimensions (exact 16:10 thumbnail).
pub(crate) const TILE_WIDTH: u32 = 480;
pub(crate) const TILE_HEIGHT: u32 = 300;
pub(crate) const CONTACT_COLUMNS: u32 = 3;

/// Media output format for a website shot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MediaFormat {
    /// Static `.webp` still image (1 frame at `t = 0.0s`).
    WebpStill,
    /// Muted H.264 `.mp4` (`yuv420p`, `crf 18`, 30 fps, `-movflags +faststart`)
    /// plus a matching `.webp` poster extracted from `t = 0.0s`.
    Mp4AndPoster { duration_secs: u32 },
}

/// Which fixture project backs a shot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FixtureKind {
    /// 0-error 4-layer ESP32-S31 devboard enriched with populated color-coded
    /// floorplan zones & corridors.
    Esp32Floorplan,
    /// 0-error 4-layer ESP32-S31 devboard with parametric board sketch enabled.
    Esp32Parametric,
    /// 0-error part design example (`OPA2333AIDR`).
    PartDesignOpa2333,
    /// 0-error ESP32-S31 module example.
    Esp32WroomModule,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct CameraPose {
    pub yaw_deg: f64,
    pub pitch_deg: f64,
    pub distance_scale: f64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum CaptureCue {
    SetPcbMode {
        frame: u32,
        mode: &'static str,
    },
    SetBoardWidthMm {
        frame: u32,
        width_mm: f64,
    },
    TogglePeel {
        frame: u32,
        peeled: bool,
    },
    SelectPart {
        frame: u32,
        designator: &'static str,
    },
    FitView {
        frame: u32,
    },
}

/// One asset in the Beta 2 website media manifest (14 plan items, 17 slugs).
#[derive(Clone, Debug)]
pub(crate) struct ShotSpec {
    /// Plan item number (`1..=14`).
    pub plan_item: u8,
    /// Output filename stem (`<slug>.webp` / `<slug>.mp4`).
    pub slug: &'static str,
    pub format: MediaFormat,
    pub target_location: &'static str,
    pub choreography: &'static str,
    pub fixture: FixtureKind,
    pub workspace: &'static str,
    pub pcb_mode: Option<&'static str>,
    pub show_browser: bool,
    pub show_assistant: bool,
    pub show_issues_card: bool,
    pub show_production: bool,
    pub camera_start: Option<CameraPose>,
    pub camera_end: Option<CameraPose>,
    pub cues: Vec<CaptureCue>,
}

impl ShotSpec {
    pub(crate) fn is_still(&self) -> bool {
        matches!(self.format, MediaFormat::WebpStill)
    }

    pub(crate) fn duration_secs(&self) -> u32 {
        match self.format {
            MediaFormat::WebpStill => 0,
            MediaFormat::Mp4AndPoster { duration_secs } => duration_secs,
        }
    }

    pub(crate) fn frame_count(&self, fps: u32, duration_override: Option<u32>) -> u32 {
        match self.format {
            MediaFormat::WebpStill => 1,
            MediaFormat::Mp4AndPoster { duration_secs } => {
                let secs = duration_override.unwrap_or(duration_secs).max(1);
                secs.saturating_mul(fps.max(1))
            }
        }
    }
}

/// The complete 14-item (17-asset) Beta 2 production website manifest.
pub(crate) fn manifest() -> Vec<ShotSpec> {
    vec![
        // #1: ViewToggle (4 WebP stills on the SAME 0-error 4-layer board with floorplan zones)
        ShotSpec {
            plan_item: 1,
            slug: "view-2d",
            format: MediaFormat::WebpStill,
            target_location: "Homepage ViewToggle",
            choreography: "0-error 4-layer board in 2D Layout with populated floorplan zones",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: None,
            camera_end: None,
            cues: vec![],
        },
        ShotSpec {
            plan_item: 1,
            slug: "view-floorplan",
            format: MediaFormat::WebpStill,
            target_location: "Homepage ViewToggle",
            choreography: "Same 0-error 4-layer board in Floorplan mode with color-coded zones & corridors",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("floorplan"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: None,
            camera_end: None,
            cues: vec![],
        },
        ShotSpec {
            plan_item: 1,
            slug: "view-3d",
            format: MediaFormat::WebpStill,
            target_location: "Homepage ViewToggle",
            choreography: "Same 0-error 4-layer board in studio PBR 3D isometric view",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("3d"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 30.0,
                pitch_deg: 38.0,
                distance_scale: 1.40,
            }),
            camera_end: None,
            cues: vec![],
        },
        ShotSpec {
            plan_item: 1,
            slug: "view-peel",
            format: MediaFormat::WebpStill,
            target_location: "Homepage ViewToggle",
            choreography: "40-degree isometric peeled 3D stackup exposing all 4 real-thickness copper layers and via barrels",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("peel"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 36.0,
                pitch_deg: 40.0,
                distance_scale: 1.38,
            }),
            camera_end: None,
            cues: vec![],
        },
        // #2: parametric-pcb (8s)
        ShotSpec {
            plan_item: 2,
            slug: "parametric-pcb",
            format: MediaFormat::Mp4AndPoster { duration_secs: 8 },
            target_location: "Homepage Parametric & /parametric-3d-pcb",
            choreography: "Board Parameters card visible; live width update resizes outline and copper fills cleanly with 0 errors",
            fixture: FixtureKind::Esp32Parametric,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: None,
            camera_end: None,
            cues: vec![
                CaptureCue::FitView { frame: 0 },
                CaptureCue::SetBoardWidthMm {
                    frame: 60,
                    width_mm: 48.0,
                },
                CaptureCue::SetBoardWidthMm {
                    frame: 150,
                    width_mm: 42.0,
                },
            ],
        },
        // #3: dimension-3d (7s)
        ShotSpec {
            plan_item: 3,
            slug: "dimension-3d",
            format: MediaFormat::Mp4AndPoster { duration_secs: 7 },
            target_location: "Homepage Parametric & /parametric-3d-pcb",
            choreography: "3D view of board with smooth scripted camera arc highlighting edge-anchored USB-C receptacle placement",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("3d"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 20.0,
                pitch_deg: 36.0,
                distance_scale: 1.38,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 62.0,
                pitch_deg: 42.0,
                distance_scale: 1.18,
            }),
            cues: vec![CaptureCue::SelectPart {
                frame: 30,
                designator: "J1",
            }],
        },
        // #4: sparkroute-shove (10s)
        ShotSpec {
            plan_item: 4,
            slug: "sparkroute-shove",
            format: MediaFormat::Mp4AndPoster { duration_secs: 10 },
            target_location: "Homepage Routing & /autorouter",
            choreography: "Clean 4-layer routed board with bus inspection and 2D-to-3D trace verification, 0 DRC errors",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 24.0,
                pitch_deg: 40.0,
                distance_scale: 1.38,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 62.0,
                pitch_deg: 36.0,
                distance_scale: 1.26,
            }),
            cues: vec![
                CaptureCue::SelectPart {
                    frame: 45,
                    designator: "U1",
                },
                CaptureCue::SetPcbMode {
                    frame: 180,
                    mode: "peel",
                },
            ],
        },
        // #5: production-odb (8s)
        ShotSpec {
            plan_item: 5,
            slug: "production-odb",
            format: MediaFormat::Mp4AndPoster { duration_secs: 8 },
            target_location: "Homepage Production & /fabrication-and-bom",
            choreography: "Production panel open beside 0-error board with pre-selected output folder (zero OS file picker)",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: true,
            camera_start: Some(CameraPose {
                yaw_deg: 26.0,
                pitch_deg: 38.0,
                distance_scale: 1.42,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 48.0,
                pitch_deg: 40.0,
                distance_scale: 1.34,
            }),
            cues: vec![CaptureCue::SetPcbMode {
                frame: 120,
                mode: "3d",
            }],
        },
        // #6: guided-build (12s)
        ShotSpec {
            plan_item: 6,
            slug: "guided-build",
            format: MediaFormat::Mp4AndPoster { duration_secs: 12 },
            target_location: "Homepage Assistant & /ai-pcb-design",
            choreography: "Split view with uncropped Assistant column beside centered board progressing from Floorplan to Layout to 3D",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("floorplan"),
            show_browser: false,
            show_assistant: true,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 20.0,
                pitch_deg: 36.0,
                distance_scale: 1.42,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 64.0,
                pitch_deg: 40.0,
                distance_scale: 1.32,
            }),
            cues: vec![
                CaptureCue::SetPcbMode {
                    frame: 110,
                    mode: "layout",
                },
                CaptureCue::SetPcbMode {
                    frame: 220,
                    mode: "3d",
                },
            ],
        },
        // #7: floorplan-live (9s)
        ShotSpec {
            plan_item: 7,
            slug: "floorplan-live",
            format: MediaFormat::Mp4AndPoster { duration_secs: 9 },
            target_location: "Homepage One Model & /floorplan-and-placement",
            choreography: "Populated 4-layer board in Floorplan mode transitioning smoothly into peeled 3D copper stackup",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("floorplan"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 26.0,
                pitch_deg: 40.0,
                distance_scale: 1.40,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 68.0,
                pitch_deg: 36.0,
                distance_scale: 1.28,
            }),
            cues: vec![CaptureCue::SetPcbMode {
                frame: 120,
                mode: "peel",
            }],
        },
        // #8: gpu-placement (9s)
        ShotSpec {
            plan_item: 8,
            slug: "gpu-placement",
            format: MediaFormat::Mp4AndPoster { duration_secs: 9 },
            target_location: "Homepage Assistant & /floorplan-and-placement",
            choreography: "Clean board centered with Production & Issues closed and Assistant cleanly uncropped beside layout",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: false,
            show_assistant: true,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 30.0,
                pitch_deg: 38.0,
                distance_scale: 1.42,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 55.0,
                pitch_deg: 42.0,
                distance_scale: 1.32,
            }),
            cues: vec![
                CaptureCue::SetPcbMode {
                    frame: 90,
                    mode: "floorplan",
                },
                CaptureCue::SetPcbMode {
                    frame: 180,
                    mode: "3d",
                },
            ],
        },
        // #9: visual-3d-review (10s)
        ShotSpec {
            plan_item: 9,
            slug: "visual-3d-review",
            format: MediaFormat::Mp4AndPoster { duration_secs: 10 },
            target_location: "Homepage 3D & /parametric-3d-pcb",
            choreography: "Smooth scripted 3D orbit on 0-error multi-part board with mid-orbit peeled copper inspection",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("3d"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 24.0,
                pitch_deg: 36.0,
                distance_scale: 1.40,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 112.0,
                pitch_deg: 42.0,
                distance_scale: 1.24,
            }),
            cues: vec![
                CaptureCue::TogglePeel {
                    frame: 150,
                    peeled: true,
                },
                CaptureCue::TogglePeel {
                    frame: 225,
                    peeled: false,
                },
            ],
        },
        // #10: schematic-buses (8s)
        ShotSpec {
            plan_item: 10,
            slug: "schematic-buses",
            format: MediaFormat::Mp4AndPoster { duration_secs: 8 },
            target_location: "Homepage One Model & /how-it-works",
            choreography: "Readable Schematic workspace on 0-issue ESP32-S31 project with clean Browser tree",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "schematic",
            pcb_mode: None,
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: None,
            camera_end: None,
            cues: vec![],
        },
        // #11: kicad-import (9s)
        ShotSpec {
            plan_item: 11,
            slug: "kicad-import",
            format: MediaFormat::Mp4AndPoster { duration_secs: 9 },
            target_location: "/kicad-import & Homepage Schematic strip",
            choreography: "Clean imported board with all nets resolved switching directly into real-thickness 3D orbit",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("layout"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 22.0,
                pitch_deg: 36.0,
                distance_scale: 1.40,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 76.0,
                pitch_deg: 40.0,
                distance_scale: 1.28,
            }),
            cues: vec![CaptureCue::SetPcbMode {
                frame: 90,
                mode: "3d",
            }],
        },
        // #12: datasheet-to-part (10s)
        ShotSpec {
            plan_item: 12,
            slug: "datasheet-to-part",
            format: MediaFormat::Mp4AndPoster { duration_secs: 10 },
            target_location: "Homepage Parts & /datasheet-to-part",
            choreography: "Part workspace showing drafted symbol, typed pin table, footprint, and parametric 3D model",
            fixture: FixtureKind::PartDesignOpa2333,
            workspace: "part",
            pcb_mode: None,
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: None,
            camera_end: None,
            cues: vec![],
        },
        // #13: hub-coop-programs (10s)
        ShotSpec {
            plan_item: 13,
            slug: "hub-coop-programs",
            format: MediaFormat::Mp4AndPoster { duration_secs: 10 },
            target_location: "Homepage Hub & Teams & /teams-and-collaboration",
            choreography: "Shared multi-board workspace framing clean 2D and 3D review views with 0 errors",
            fixture: FixtureKind::Esp32WroomModule,
            workspace: "pcb",
            pcb_mode: Some("3d"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 20.0,
                pitch_deg: 38.0,
                distance_scale: 1.40,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 82.0,
                pitch_deg: 34.0,
                distance_scale: 1.28,
            }),
            cues: vec![],
        },
        // #14: ten-k-vias-3d (8s)
        ShotSpec {
            plan_item: 14,
            slug: "ten-k-vias-3d",
            format: MediaFormat::Mp4AndPoster { duration_secs: 8 },
            target_location: "/benchmarks",
            choreography: "DRC-clean stitched 4-layer board in smooth 3D orbit zooming onto plated via barrels in peeled copper view",
            fixture: FixtureKind::Esp32Floorplan,
            workspace: "pcb",
            pcb_mode: Some("peel"),
            show_browser: true,
            show_assistant: false,
            show_issues_card: false,
            show_production: false,
            camera_start: Some(CameraPose {
                yaw_deg: 28.0,
                pitch_deg: 38.0,
                distance_scale: 1.38,
            }),
            camera_end: Some(CameraPose {
                yaw_deg: 95.0,
                pitch_deg: 44.0,
                distance_scale: 0.96,
            }),
            cues: vec![],
        },
    ]
}

/// Parsed CLI options for `cargo xtask record-website`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Options {
    pub shots: Vec<String>,
    pub out_dir: PathBuf,
    pub contact_sheet_only: bool,
    pub list_only: bool,
    pub fps: u32,
    pub duration_override: Option<u32>,
}

impl Options {
    pub(crate) fn parse(args: &[String], default_out: PathBuf) -> Result<Self> {
        let mut shots = Vec::new();
        let mut out_dir = default_out;
        let mut contact_sheet_only = false;
        let mut list_only = false;
        let mut fps = NATIVE_FPS;
        let mut duration_override = None;

        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--shot" => {
                    let val = args
                        .get(i + 1)
                        .ok_or("--shot requires a value (<slug|view-toggle|all>)")?;
                    for part in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                        shots.push(part.to_owned());
                    }
                    i += 2;
                }
                "--out" => {
                    let val = args.get(i + 1).ok_or("--out requires a directory path")?;
                    out_dir = PathBuf::from(val);
                    i += 2;
                }
                "--contact-sheet-only" => {
                    contact_sheet_only = true;
                    i += 1;
                }
                "--list" => {
                    list_only = true;
                    i += 1;
                }
                "--fps" => {
                    let val = args.get(i + 1).ok_or("--fps requires an integer")?;
                    fps = val
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --fps value: {val}"))?;
                    if fps == 0 {
                        return Err("--fps must be at least 1".into());
                    }
                    i += 2;
                }
                "--duration-override" => {
                    let val = args
                        .get(i + 1)
                        .ok_or("--duration-override requires seconds")?;
                    let secs = val
                        .parse::<u32>()
                        .map_err(|_| format!("invalid --duration-override value: {val}"))?;
                    if secs == 0 {
                        return Err("--duration-override must be at least 1".into());
                    }
                    duration_override = Some(secs);
                    i += 2;
                }
                other => {
                    return Err(format!(
                        "unknown record-website flag: {other}\n\
                         usage: cargo xtask record-website [--shot <slug|view-toggle|all>] [--out <dir>] [--contact-sheet-only] [--list]"
                    )
                    .into());
                }
            }
        }
        if shots.is_empty() {
            shots.push("all".to_owned());
        }
        Ok(Self {
            shots,
            out_dir,
            contact_sheet_only,
            list_only,
            fps,
            duration_override,
        })
    }
}

/// Resolve requested `--shot` selectors against the manifest.
pub(crate) fn select_shots(selectors: &[String], all: &[ShotSpec]) -> Result<Vec<ShotSpec>> {
    let mut chosen = Vec::new();
    let mut seen = BTreeSet::new();
    for sel in selectors {
        match sel.as_str() {
            "all" => {
                for shot in all {
                    if seen.insert(shot.slug) {
                        chosen.push(shot.clone());
                    }
                }
            }
            "view-toggle" => {
                for shot in all.iter().filter(|s| s.plan_item == 1) {
                    if seen.insert(shot.slug) {
                        chosen.push(shot.clone());
                    }
                }
            }
            slug => {
                let Some(found) = all.iter().find(|s| s.slug == slug) else {
                    let known: Vec<&str> = all.iter().map(|s| s.slug).collect();
                    return Err(format!(
                        "unknown shot slug {slug:?}; valid slugs: {}",
                        known.join(", ")
                    )
                    .into());
                };
                if seen.insert(found.slug) {
                    chosen.push(found.clone());
                }
            }
        }
    }
    Ok(chosen)
}

/// Probed properties of a rendered `.mp4` or `.webp` asset.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct MediaProbe {
    pub width: u32,
    pub height: u32,
    pub codec_name: String,
    pub pix_fmt: String,
    pub audio_streams: usize,
    pub duration_secs: Option<f64>,
}

/// Strict §1 dimension, 16:10 aspect-ratio, codec, and silent-track validator.
pub(crate) fn validate_media(
    slug: &str,
    is_mp4: bool,
    probe: &MediaProbe,
    expected_w: u32,
    expected_h: u32,
) -> Result<()> {
    if probe.width == 0 || probe.height == 0 {
        return Err(format!(
            "{slug}: invalid media dimensions {}x{}",
            probe.width, probe.height
        )
        .into());
    }
    if u64::from(probe.width) * ASPECT_DEN != u64::from(probe.height) * ASPECT_NUM {
        return Err(format!(
            "{slug}: aspect ratio violation: got {}x{} (must be exact 16:10, zero cropping)",
            probe.width, probe.height
        )
        .into());
    }
    if probe.width != expected_w || probe.height != expected_h {
        return Err(format!(
            "{slug}: unexpected resolution {}x{} (expected native {}x{})",
            probe.width, probe.height, expected_w, expected_h
        )
        .into());
    }
    if is_mp4 {
        if probe.codec_name != "h264" {
            return Err(format!(
                "{slug}: expected H.264 video codec, got {:?}",
                probe.codec_name
            )
            .into());
        }
        if probe.pix_fmt != "yuv420p" {
            return Err(format!(
                "{slug}: expected yuv420p pixel format, got {:?}",
                probe.pix_fmt
            )
            .into());
        }
        if probe.audio_streams > 0 {
            return Err(format!(
                "{slug}: MP4 must be muted (-an), found {} audio stream(s)",
                probe.audio_streams
            )
            .into());
        }
    }
    Ok(())
}

/// Verify that a captured shot reported zero DRC/ERC errors.
pub(crate) fn validate_zero_errors(slug: &str, errors: usize) -> Result<()> {
    if errors != 0 {
        return Err(format!(
            "{slug}: capture reported {errors} DRC/ERC error(s); §1 rule 2 requires 0 errors"
        )
        .into());
    }
    Ok(())
}

/// Describes one row in the generated 3-column contact sheet (`t=0`, `t=mid`, `t=end`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContactRow {
    pub slug: String,
    pub left_label: String,
    pub mid_label: String,
    pub right_label: String,
    pub left_frame: PathBuf,
    pub mid_frame: PathBuf,
    pub right_frame: PathBuf,
}

/// Output pixel dimensions for a contact sheet with `row_count` rows.
pub(crate) fn contact_sheet_dimensions(row_count: usize) -> (u32, u32) {
    let rows = u32::try_from(row_count.max(1)).unwrap_or(1);
    (TILE_WIDTH * CONTACT_COLUMNS, TILE_HEIGHT * rows)
}

/// Build the `ffmpeg` `filter_complex` expression that scales and labels each
/// 3-column contact-sheet row and stacks all rows vertically into one PNG.
pub(crate) fn build_contact_sheet_filter(rows: &[ContactRow], font_path: Option<&Path>) -> String {
    let mut parts = Vec::new();
    let mut stack_inputs = Vec::new();
    for (row_idx, row) in rows.iter().enumerate() {
        let base = row_idx * 3;
        let labels = [&row.left_label, &row.mid_label, &row.right_label];
        for (col, label) in labels.iter().enumerate() {
            let idx = base + col;
            let escaped = escape_drawtext(label);
            let tile = if let Some(font) = font_path {
                format!(
                    "[{idx}:v]scale={TILE_WIDTH}:{TILE_HEIGHT}:flags=lanczos,\
                     drawbox=x=0:y=0:w={TILE_WIDTH}:h=26:color=black@0.72:t=fill,\
                     drawtext=fontfile='{}':text='{escaped}':x=10:y=6:fontsize=15:fontcolor=white[t{idx}]",
                    escape_filter_path(font)
                )
            } else {
                format!("[{idx}:v]scale={TILE_WIDTH}:{TILE_HEIGHT}:flags=lanczos[t{idx}]")
            };
            parts.push(tile);
            stack_inputs.push(format!("[t{idx}]"));
        }
    }
    let total_rows = rows.len();
    parts.push(format!(
        "{}xstack=inputs={}:layout={}[out]",
        stack_inputs.join(""),
        total_rows * 3,
        xstack_grid_layout(total_rows, CONTACT_COLUMNS as usize)
    ));
    parts.join(";")
}

fn xstack_grid_layout(rows: usize, cols: usize) -> String {
    let mut coords = Vec::with_capacity(rows * cols);
    for r in 0..rows {
        for c in 0..cols {
            coords.push(format!(
                "{}_{}",
                c * (TILE_WIDTH as usize),
                r * (TILE_HEIGHT as usize)
            ));
        }
    }
    coords.join("|")
}

fn escape_drawtext(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

fn escape_filter_path(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

/// Entrypoint for `cargo xtask record-website`.
pub(crate) fn run(args: &[String]) -> Result<()> {
    let repo = root()?;
    let default_out = repo.join("target/website-media");
    let opts = Options::parse(args, default_out)?;
    let all = manifest();

    if opts.list_only {
        println!(
            "Sparksmith Beta 2 Website Media Manifest ({} assets across 14 plan items, {}x{} @ {} fps):",
            all.len(),
            NATIVE_WIDTH,
            NATIVE_HEIGHT,
            NATIVE_FPS
        );
        for shot in &all {
            let kind = match shot.format {
                MediaFormat::WebpStill => "WebP still".to_owned(),
                MediaFormat::Mp4AndPoster { duration_secs } => {
                    format!("{duration_secs}s MP4 + WebP")
                }
            };
            println!(
                "  #{:>2}  {:<18}  {:<18}  {}  — {}",
                shot.plan_item, shot.slug, kind, shot.target_location, shot.choreography
            );
        }
        return Ok(());
    }

    let selected = select_shots(&opts.shots, &all)?;
    std::fs::create_dir_all(&opts.out_dir)?;

    let ffmpeg = find_tool("FFMPEG", "ffmpeg", &["ffmpeg-full", "ffmpeg"])?;
    let ffprobe = find_tool("FFPROBE", "ffprobe", &["ffmpeg-full", "ffmpeg"])?;

    if !opts.contact_sheet_only {
        let desktop = find_desktop_binary(&repo)?;
        let xvfb = if cfg!(target_os = "linux") && std::env::var_os("DISPLAY").is_none() {
            Some(find_tool("XVFB_RUN", "xvfb-run", &["xvfb-run"])?)
        } else {
            None
        };
        let vk_icd = discover_linux_vk_icd(xvfb.is_some());

        let scratch = tempfile::tempdir()?;
        let fixtures = prepare_fixtures(&repo, scratch.path())?;

        for shot in &selected {
            capture_one_shot(
                &repo,
                &desktop,
                &ffmpeg,
                &ffprobe,
                xvfb.as_deref(),
                vk_icd.as_deref(),
                &fixtures,
                shot,
                &opts,
            )?;
        }
    }

    let sheet_path = generate_contact_sheet(&repo, &ffmpeg, &ffprobe, &opts.out_dir, &selected)?;
    println!("contact sheet written: {}", sheet_path.display());
    Ok(())
}

struct PreparedFixtures {
    esp32_floorplan: PathBuf,
    esp32_parametric: PathBuf,
    part_opa2333: PathBuf,
    esp32_wroom: PathBuf,
}

impl PreparedFixtures {
    fn path_for(&self, kind: FixtureKind) -> &Path {
        match kind {
            FixtureKind::Esp32Floorplan => &self.esp32_floorplan,
            FixtureKind::Esp32Parametric => &self.esp32_parametric,
            FixtureKind::PartDesignOpa2333 => &self.part_opa2333,
            FixtureKind::Esp32WroomModule => &self.esp32_wroom,
        }
    }
}

fn prepare_fixtures(repo: &Path, scratch: &Path) -> Result<PreparedFixtures> {
    let esp32_src = repo.join("examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    let opa_src = repo.join("examples/opa2333-mcp-1/OPA2333AIDR.sparksmith");
    let wroom_src = repo.join("examples/esp32-s31-wroom-3/esp32-s31-wroom-3.sparksmith");

    // Pre-seed a clean 0-error 4-layer ESP32-S31 project with populated
    // color-coded floorplan zones & corridors so all 4 ViewToggle shots and
    // floorplan clips share the exact same hero board.
    let esp32_floorplan = scratch.join("esp32-s31-floorplan.sparksmith");
    build_esp32_floorplan_fixture(&esp32_src, &esp32_floorplan)?;

    let esp32_parametric = scratch.join("esp32-s31-parametric.sparksmith");
    std::fs::copy(&esp32_floorplan, &esp32_parametric)?;

    let part_opa2333 = scratch.join("OPA2333AIDR.sparksmith");
    std::fs::copy(&opa_src, &part_opa2333)?;

    let esp32_wroom = scratch.join("esp32-s31-wroom-3.sparksmith");
    std::fs::copy(&wroom_src, &esp32_wroom)?;

    Ok(PreparedFixtures {
        esp32_floorplan,
        esp32_parametric,
        part_opa2333,
        esp32_wroom,
    })
}

fn pt_mm(x: f64, y: f64) -> Result<PointMm> {
    Ok(PointMm(PointNm::from_mm_f64_rounded([x, y])?))
}

fn build_esp32_floorplan_fixture(src: &Path, dst: &Path) -> Result<()> {
    let context = sparksmith_io::standards::shipped_context()?;
    let _guard = context.enter();
    let mut engine = Engine::placeholder();
    engine.replace_document(sparksmith_io::read_project(src)?)?;
    let [bw, bh] = engine.project().board_size;

    // Only seed floorplan zones if the board doesn't already carry them.
    if engine
        .project()
        .floorplan
        .layer(CopperLayer::Top)
        .is_none_or(|l| l.areas.is_empty())
    {
        // Stay cleanly inside the board outline's outside fillets, bottom USB tab
        // (y = 1 mm), and top antenna notch (5.5 mm deep at the top edge).
        let x0 = (bw * 0.08).max(3.5);
        let x1 = (bw * 0.92).min(bw - 3.5);
        let y0 = (bh * 0.07).max(4.0);
        let y1 = (bh * 0.88).min(bh - 7.0);
        let mid_x = (x0 + x1) * 0.5;
        let split_y = y0 + (y1 - y0) * 0.56;
        let lower_hi = split_y - 1.5;
        let right_mid_y = y0 + (lower_hi - y0) * 0.54;

        struct ZoneSeed<'a> {
            name: &'a str,
            function: &'a str,
            purpose: &'a str,
            corners: [(f64, f64); 4],
        }
        let zones = [
            ZoneSeed {
                name: "ESP32-S31 RF & MCU",
                function: "rf",
                purpose: "Wireless module and primary MCU core",
                corners: [(x0, split_y), (x1, split_y), (x1, y1), (x0, y1)],
            },
            ZoneSeed {
                name: "Power & USB-C",
                function: "power",
                purpose: "USB-C input, ESD protection, and 3V3 buck regulator",
                corners: [
                    (x0, y0),
                    (mid_x - 1.0, y0),
                    (mid_x - 1.0, lower_hi),
                    (x0, lower_hi),
                ],
            },
            ZoneSeed {
                name: "GPIO Expansion",
                function: "digital",
                purpose: "2.54 mm edge headers and peripheral buses",
                corners: [
                    (mid_x + 1.0, y0),
                    (x1, y0),
                    (x1, right_mid_y - 0.75),
                    (mid_x + 1.0, right_mid_y - 0.75),
                ],
            },
            ZoneSeed {
                name: "Debug & Reset",
                function: "analog",
                purpose: "Boot/reset buttons, LEDs, and UART header",
                corners: [
                    (mid_x + 1.0, right_mid_y + 0.75),
                    (x1, right_mid_y + 0.75),
                    (x1, lower_hi),
                    (mid_x + 1.0, lower_hi),
                ],
            },
        ];

        for zone in zones {
            let mut points = Vec::with_capacity(4);
            for (x, y) in zone.corners {
                points.push(pt_mm(x, y)?);
            }
            engine.apply(
                engine.revision(),
                Operation::Plan(PlanCommand::AreaAdd {
                    layer: CopperLayer::Top,
                    name: zone.name.to_owned(),
                    points,
                    uses: vec![AreaUse::Parts],
                    function: Some(zone.function.to_owned()),
                    members: AreaMembers::default(),
                    pour_net: None,
                    purpose: zone.purpose.to_owned(),
                    rationale: None,
                }),
            )?;
        }

        struct CorridorSeed<'a> {
            name: &'a str,
            spine: [(f64, f64); 2],
            width_mm: f64,
        }
        let corridors = [
            CorridorSeed {
                name: "USB Diff Pair",
                spine: [(x0 + 2.0, lower_hi + 0.75), (mid_x + 4.0, lower_hi + 0.75)],
                width_mm: 1.4,
            },
            CorridorSeed {
                name: "SPI Control Bus",
                spine: [(mid_x, y0 + 2.0), (mid_x, split_y + 2.0)],
                width_mm: 1.6,
            },
        ];
        for corridor in corridors {
            engine.apply(
                engine.revision(),
                Operation::Plan(PlanCommand::CorridorAdd {
                    layer: CopperLayer::Top,
                    name: corridor.name.to_owned(),
                    net_groups: Vec::new(),
                    spine: vec![
                        pt_mm(corridor.spine[0].0, corridor.spine[0].1)?,
                        pt_mm(corridor.spine[1].0, corridor.spine[1].1)?,
                    ],
                    width: Length(Nm::from_mm_f64_rounded(corridor.width_mm)?),
                    start_order: Vec::new(),
                    end_order: Vec::new(),
                    reference_layer: None,
                    crossing: CrossingPolicy::AllowByVia,
                    fast_lane: false,
                    rationale: None,
                }),
            )?;
        }
    }

    let _ = engine.refill_stale();

    // Verify 0 DRC/ERC errors before any capture begins.
    if let QueryResult::Issues(report) = engine.query(Query::Issues {
        scope: IssueScope::All,
    })? {
        if report.counts.error > 0 {
            for row in &report.rows {
                eprintln!(
                    "  fixture issue [{:?}]: {} — {}",
                    row.severity, row.group.code, row.title
                );
            }
        }
        validate_zero_errors("esp32-s31-floorplan fixture", report.counts.error)?;
    }

    sparksmith_io::write_project(dst, &engine.to_file())?;
    Ok(())
}

fn scale_cue_frame(cue: &CaptureCue, default_frames: u32, target_frames: u32) -> CaptureCue {
    let scale = |frame: u32| -> u32 {
        if default_frames == target_frames || default_frames == 0 {
            frame
        } else {
            let scaled = (u64::from(frame) * u64::from(target_frames)) / u64::from(default_frames);
            u32::try_from(scaled).unwrap_or(frame)
        }
    };
    match cue {
        CaptureCue::SetPcbMode { frame, mode } => CaptureCue::SetPcbMode {
            frame: scale(*frame),
            mode,
        },
        CaptureCue::SetBoardWidthMm { frame, width_mm } => CaptureCue::SetBoardWidthMm {
            frame: scale(*frame),
            width_mm: *width_mm,
        },
        CaptureCue::TogglePeel { frame, peeled } => CaptureCue::TogglePeel {
            frame: scale(*frame),
            peeled: *peeled,
        },
        CaptureCue::SelectPart { frame, designator } => CaptureCue::SelectPart {
            frame: scale(*frame),
            designator,
        },
        CaptureCue::FitView { frame } => CaptureCue::FitView {
            frame: scale(*frame),
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn capture_one_shot(
    repo: &Path,
    desktop: &Path,
    ffmpeg: &Path,
    ffprobe: &Path,
    xvfb: Option<&Path>,
    vk_icd: Option<&Path>,
    fixtures: &PreparedFixtures,
    shot: &ShotSpec,
    opts: &Options,
) -> Result<()> {
    let run_dir = tempfile::tempdir()?;
    let frames_dir = run_dir.path().join("frames");
    let config_dir = run_dir.path().join("config");
    let cache_dir = run_dir.path().join("cache");
    let recovery_dir = run_dir.path().join("recovery");
    let export_dir = run_dir.path().join("fab-export");
    for d in [
        &frames_dir,
        &config_dir,
        &cache_dir,
        &recovery_dir,
        &export_dir,
    ] {
        std::fs::create_dir_all(d)?;
    }

    // Copy the fixture into the isolated run dir so no shot mutates another.
    let project_path = run_dir.path().join(format!("{}.sparksmith", shot.slug));
    std::fs::copy(fixtures.path_for(shot.fixture), &project_path)?;

    let frames = shot.frame_count(opts.fps, opts.duration_override);
    let default_frames = shot.frame_count(NATIVE_FPS, None).max(1);
    let scaled_cues: Vec<CaptureCue> = shot
        .cues
        .iter()
        .map(|cue| scale_cue_frame(cue, default_frames, frames))
        .collect();
    let spec_path = run_dir.path().join("capture_spec.json");
    let spec_json = serde_json::json!({
        "slug": shot.slug,
        "out_dir": frames_dir,
        "width": NATIVE_WIDTH,
        "height": NATIVE_HEIGHT,
        "fps": opts.fps,
        "frames": frames,
        "workspace": shot.workspace,
        "pcb_mode": shot.pcb_mode,
        "show_browser": shot.show_browser,
        "show_assistant": shot.show_assistant,
        "show_issues_card": shot.show_issues_card,
        "show_production": shot.show_production,
        "production_folder": export_dir,
        "camera_start": shot.camera_start,
        "camera_end": shot.camera_end,
        "cues": scaled_cues,
    });
    std::fs::write(&spec_path, serde_json::to_vec_pretty(&spec_json)?)?;

    eprintln!(
        "record-website [{}]: launching {} ({}x{}, {} frame(s))...",
        shot.slug,
        desktop.display(),
        NATIVE_WIDTH,
        NATIVE_HEIGHT,
        frames
    );

    let mut cmd = if let Some(xvfb_bin) = xvfb {
        let mut c = Command::new(xvfb_bin);
        c.args([
            "-a",
            "-s",
            &format!("-screen 0 {}x{}x24", NATIVE_WIDTH, NATIVE_HEIGHT),
        ]);
        c.arg(desktop);
        c
    } else {
        Command::new(desktop)
    };
    cmd.arg(&project_path)
        .current_dir(repo)
        .env("SPARKSMITH_CAPTURE_SPEC", &spec_path)
        .env("SPARKSMITH_CONFIG_DIR", &config_dir)
        .env("SPARKSMITH_CACHE_DIR", &cache_dir)
        .env("SPARKSMITH_RECOVERY_DIR", &recovery_dir)
        .env("SPARKSMITH_LIBRARY_DIR", repo.join("library"))
        // Clean signed-out identity: never inherit a developer or QA token.
        .env_remove("SPARKSMITH_HUB_TOKEN")
        .env_remove("SPARKSMITH_ACCOUNT_TOKEN")
        .env_remove("WAYLAND_DISPLAY");
    if let Some(icd) = vk_icd
        && std::env::var_os("VK_ICD_FILENAMES").is_none()
    {
        cmd.env("VK_ICD_FILENAMES", icd);
    }

    let output = cmd.output()?;
    if !output.status.success() {
        return Err(format!(
            "record-website [{}]: sparksmith-desktop failed ({}):\n{}",
            shot.slug,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }

    let done_path = frames_dir.join("capture_done.json");
    if !done_path.is_file() {
        return Err(format!(
            "record-website [{}]: capture_done.json missing (app exited before finishing frames)\nstderr:\n{}",
            shot.slug,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let done: serde_json::Value = serde_json::from_slice(&std::fs::read(&done_path)?)?;
    let reported_errors = done["errors"].as_u64().unwrap_or(0) as usize;
    validate_zero_errors(shot.slug, reported_errors)?;

    let first_frame = frames_dir.join("frame_00000.png");
    if !first_frame.is_file() {
        return Err(format!(
            "record-website [{}]: hero frame {} was not written",
            shot.slug,
            first_frame.display()
        )
        .into());
    }

    // Encode verified hero `.webp` still / poster at native 1600x1000.
    let webp_out = opts.out_dir.join(format!("{}.webp", shot.slug));
    run_checked(
        Command::new(ffmpeg).args([
            "-y",
            "-v",
            "error",
            "-i",
            &first_frame.to_string_lossy(),
            "-vf",
            &format!("scale={NATIVE_WIDTH}:{NATIVE_HEIGHT}:flags=lanczos"),
            "-c:v",
            "libwebp",
            "-quality",
            "92",
            &webp_out.to_string_lossy(),
        ]),
        &format!("encode {}.webp", shot.slug),
    )?;
    let webp_probe = probe_media(ffprobe, &webp_out)?;
    validate_media(shot.slug, false, &webp_probe, NATIVE_WIDTH, NATIVE_HEIGHT)?;

    if !shot.is_still() {
        let mp4_out = opts.out_dir.join(format!("{}.mp4", shot.slug));
        let frame_pattern = frames_dir.join("frame_%05d.png");
        run_checked(
            Command::new(ffmpeg).args([
                "-y",
                "-v",
                "error",
                "-framerate",
                &opts.fps.to_string(),
                "-i",
                &frame_pattern.to_string_lossy(),
                "-vf",
                &format!("scale={NATIVE_WIDTH}:{NATIVE_HEIGHT}:flags=lanczos"),
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-crf",
                "18",
                "-r",
                &opts.fps.to_string(),
                "-movflags",
                "+faststart",
                "-an",
                &mp4_out.to_string_lossy(),
            ]),
            &format!("encode {}.mp4", shot.slug),
        )?;
        let mp4_probe = probe_media(ffprobe, &mp4_out)?;
        validate_media(shot.slug, true, &mp4_probe, NATIVE_WIDTH, NATIVE_HEIGHT)?;
        println!(
            "  ok  {:<18}  {}x{}  h264 yuv420p  {} frames  -> {}, {}",
            shot.slug,
            mp4_probe.width,
            mp4_probe.height,
            frames,
            mp4_out.display(),
            webp_out.display()
        );
    } else {
        println!(
            "  ok  {:<18}  {}x{}  webp still  -> {}",
            shot.slug,
            webp_probe.width,
            webp_probe.height,
            webp_out.display()
        );
    }
    Ok(())
}

/// Extract `t = 0`, `t = mid`, and `t = end` frames for every asset present in
/// `out_dir`, verify 16:10 dimensions, and composite `contact-sheet.png`.
pub(crate) fn generate_contact_sheet(
    repo: &Path,
    ffmpeg: &Path,
    ffprobe: &Path,
    out_dir: &Path,
    shots: &[ShotSpec],
) -> Result<PathBuf> {
    let temp = tempfile::tempdir()?;
    let mut rows = Vec::new();

    for shot in shots {
        let mp4 = out_dir.join(format!("{}.mp4", shot.slug));
        let webp = out_dir.join(format!("{}.webp", shot.slug));
        if !shot.is_still() && mp4.is_file() {
            let probe = probe_media(ffprobe, &mp4)?;
            validate_media(shot.slug, true, &probe, NATIVE_WIDTH, NATIVE_HEIGHT)?;
            let dur = probe
                .duration_secs
                .unwrap_or(f64::from(shot.duration_secs()));
            let t_mid = (dur * 0.5).max(0.0);
            let t_end = (dur - 0.12).max(0.0);

            let f0 = temp.path().join(format!("{}_0.png", shot.slug));
            let fm = temp.path().join(format!("{}_mid.png", shot.slug));
            let fe = temp.path().join(format!("{}_end.png", shot.slug));
            extract_frame_at(ffmpeg, &mp4, 0.0, &f0)?;
            extract_frame_at(ffmpeg, &mp4, t_mid, &fm)?;
            extract_frame_at(ffmpeg, &mp4, t_end, &fe)?;

            rows.push(ContactRow {
                slug: shot.slug.to_owned(),
                left_label: format!("{}  t=0.0s ({}x{})", shot.slug, probe.width, probe.height),
                mid_label: format!("{}  t={t_mid:.1}s (mid)", shot.slug),
                right_label: format!("{}  t={t_end:.1}s (end)", shot.slug),
                left_frame: f0,
                mid_frame: fm,
                right_frame: fe,
            });
        } else if webp.is_file() {
            let probe = probe_media(ffprobe, &webp)?;
            validate_media(shot.slug, false, &probe, NATIVE_WIDTH, NATIVE_HEIGHT)?;

            let f0 = temp.path().join(format!("{}_still.png", shot.slug));
            let fm = temp.path().join(format!("{}_center.png", shot.slug));
            let fe = temp.path().join(format!("{}_chrome.png", shot.slug));
            // Col 1: full 16:10 frame; Col 2: 2x center detail crop; Col 3: top-left + status check.
            run_checked(
                Command::new(ffmpeg).args([
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    &webp.to_string_lossy(),
                    &f0.to_string_lossy(),
                ]),
                &format!("decode still {}", shot.slug),
            )?;
            run_checked(
                Command::new(ffmpeg).args([
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    &f0.to_string_lossy(),
                    "-vf",
                    "crop=iw/2:ih/2:iw/4:ih/4",
                    &fm.to_string_lossy(),
                ]),
                &format!("center detail {}", shot.slug),
            )?;
            run_checked(
                Command::new(ffmpeg).args([
                    "-y",
                    "-v",
                    "error",
                    "-i",
                    &f0.to_string_lossy(),
                    "-vf",
                    "crop=iw/2:ih/2:iw/2:0",
                    &fe.to_string_lossy(),
                ]),
                &format!("chrome detail {}", shot.slug),
            )?;

            rows.push(ContactRow {
                slug: shot.slug.to_owned(),
                left_label: format!(
                    "{}  still ({}x{} 16:10)",
                    shot.slug, probe.width, probe.height
                ),
                mid_label: format!("{}  center 2x detail", shot.slug),
                right_label: format!("{}  top-right chrome", shot.slug),
                left_frame: f0,
                mid_frame: fm,
                right_frame: fe,
            });
        }
    }

    if rows.is_empty() {
        return Err(format!(
            "no captured .mp4 or .webp assets found in {} for the selected shots",
            out_dir.display()
        )
        .into());
    }

    let font = repo.join("crates/ui/assets/fonts/ibm-plex-sans/IBMPlexSans-Variable.ttf");
    let font_opt = font.is_file().then_some(font.as_path());
    let filter = build_contact_sheet_filter(&rows, font_opt);

    let sheet_path = out_dir.join("contact-sheet.png");
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error"]);
    for row in &rows {
        cmd.args(["-i", &row.left_frame.to_string_lossy()]);
        cmd.args(["-i", &row.mid_frame.to_string_lossy()]);
        cmd.args(["-i", &row.right_frame.to_string_lossy()]);
    }
    cmd.args([
        "-filter_complex",
        &filter,
        "-map",
        "[out]",
        "-frames:v",
        "1",
        &sheet_path.to_string_lossy(),
    ]);
    run_checked(&mut cmd, "compose contact-sheet.png")?;
    let (want_w, want_h) = contact_sheet_dimensions(rows.len());
    let sheet_probe = probe_media(ffprobe, &sheet_path)?;
    if sheet_probe.width != want_w || sheet_probe.height != want_h {
        return Err(format!(
            "contact-sheet.png has unexpected dimensions {}x{} (expected {}x{})",
            sheet_probe.width, sheet_probe.height, want_w, want_h
        )
        .into());
    }
    Ok(sheet_path)
}

fn extract_frame_at(ffmpeg: &Path, video: &Path, seconds: f64, out_png: &Path) -> Result<()> {
    run_checked(
        Command::new(ffmpeg).args([
            "-y",
            "-v",
            "error",
            "-ss",
            &format!("{seconds:.3}"),
            "-i",
            &video.to_string_lossy(),
            "-frames:v",
            "1",
            &out_png.to_string_lossy(),
        ]),
        &format!("extract frame @{seconds:.2}s from {}", video.display()),
    )
}

pub(crate) fn probe_media(ffprobe: &Path, path: &Path) -> Result<MediaProbe> {
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type,codec_name,width,height,pix_fmt",
            "-show_entries",
            "format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "ffprobe failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    let parsed: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    parse_ffprobe_json(&parsed)
}

pub(crate) fn parse_ffprobe_json(v: &serde_json::Value) -> Result<MediaProbe> {
    let streams = v["streams"]
        .as_array()
        .ok_or("ffprobe output missing streams array")?;
    let video = streams
        .iter()
        .find(|s| s["codec_type"].as_str() == Some("video"))
        .ok_or("ffprobe output has no video stream")?;
    let audio_streams = streams
        .iter()
        .filter(|s| s["codec_type"].as_str() == Some("audio"))
        .count();
    let width = u32::try_from(video["width"].as_u64().ok_or("missing video width")?)?;
    let height = u32::try_from(video["height"].as_u64().ok_or("missing video height")?)?;
    let codec_name = video["codec_name"].as_str().unwrap_or_default().to_owned();
    let pix_fmt = video["pix_fmt"].as_str().unwrap_or_default().to_owned();
    let duration_secs = v["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok());
    Ok(MediaProbe {
        width,
        height,
        codec_name,
        pix_fmt,
        audio_streams,
        duration_secs,
    })
}

fn run_checked(cmd: &mut Command, label: &str) -> Result<()> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(format!(
            "{label} failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )
        .into());
    }
    Ok(())
}

fn find_desktop_binary(repo: &Path) -> Result<PathBuf> {
    if let Some(env_bin) = std::env::var_os("SPARKSMITH_DESKTOP_BIN") {
        let p = PathBuf::from(env_bin);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("SPARKSMITH_DESKTOP_BIN does not exist: {}", p.display()).into());
    }
    let name = if cfg!(windows) {
        "sparksmith-desktop.exe"
    } else {
        "sparksmith-desktop"
    };
    let mut candidates = Vec::new();
    if let Ok(target) = cargo_metadata_target() {
        candidates.push(target.join("ci").join(name));
        candidates.push(target.join("debug").join(name));
        candidates.push(target.join("release").join(name));
    }
    candidates.push(repo.join("target/nix/ci").join(name));
    candidates.push(repo.join("target/ci").join(name));
    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }
    Err(
        "sparksmith-desktop binary not found; build it first with:\n  \
         cargo build --locked --profile ci -p sparksmith\n  \
         (or set SPARKSMITH_DESKTOP_BIN)"
            .into(),
    )
}

fn find_tool(env_var: &str, bin: &str, nix_prefixes: &[&str]) -> Result<PathBuf> {
    if let Some(val) = std::env::var_os(env_var) {
        let p = PathBuf::from(val);
        if p.is_file() {
            return Ok(p);
        }
        return Err(format!("{env_var} points to missing binary: {}", p.display()).into());
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join(bin);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    // NixOS fallback: locate binary in /nix/store when not exposed on PATH.
    if let Ok(entries) = std::fs::read_dir("/nix/store") {
        let mut found: Vec<(usize, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name();
                let name = name.to_str()?;
                let matched = nix_prefixes.iter().position(|pref| name.contains(pref))?;
                let candidate = e.path().join("bin").join(bin);
                candidate.is_file().then_some((matched, candidate))
            })
            .collect();
        found.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        if let Some((_, path)) = found.into_iter().next() {
            return Ok(path);
        }
    }
    Err(format!("required tool `{bin}` not found on PATH (or set {env_var}=/path/to/{bin})").into())
}

fn discover_linux_vk_icd(using_xvfb: bool) -> Option<PathBuf> {
    if !cfg!(target_os = "linux") || std::env::var_os("VK_ICD_FILENAMES").is_some() {
        return None;
    }
    // Xvfb lacks DRI3 presentation, so hardware ICDs (radeon/intel) refuse to
    // create a swapchain under Xvfb; Lavapipe (lvp_icd) presents cleanly on Xvfb.
    let has_drm = !using_xvfb && Path::new("/dev/dri/renderD128").exists();
    let preferred = if has_drm {
        [
            "radeon_icd.x86_64.json",
            "intel_icd.x86_64.json",
            "lvp_icd.x86_64.json",
        ]
    } else {
        [
            "lvp_icd.x86_64.json",
            "radeon_icd.x86_64.json",
            "intel_icd.x86_64.json",
        ]
    };
    let entries = std::fs::read_dir("/nix/store").ok()?;
    let mut mesa_dirs: Vec<PathBuf> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let s = name.to_str()?;
            if s.contains("-mesa-") && !s.ends_with(".drv") {
                let icd_dir = e.path().join("share/vulkan/icd.d");
                icd_dir.is_dir().then_some(icd_dir)
            } else {
                None
            }
        })
        .collect();
    mesa_dirs.sort();
    mesa_dirs.reverse();
    for icd_name in preferred {
        for dir in &mesa_dirs {
            let candidate = dir.join(icd_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_covers_all_14_plan_items_and_17_unique_slugs() {
        let shots = manifest();
        assert_eq!(shots.len(), 17, "4 ViewToggle stills + 13 animated clips");
        let slugs: BTreeSet<&str> = shots.iter().map(|s| s.slug).collect();
        assert_eq!(slugs.len(), 17, "every shot slug must be unique");

        let required = [
            "view-2d",
            "view-floorplan",
            "view-3d",
            "view-peel",
            "parametric-pcb",
            "dimension-3d",
            "sparkroute-shove",
            "production-odb",
            "guided-build",
            "floorplan-live",
            "gpu-placement",
            "visual-3d-review",
            "schematic-buses",
            "kicad-import",
            "datasheet-to-part",
            "hub-coop-programs",
            "ten-k-vias-3d",
        ];
        for slug in required {
            assert!(slugs.contains(slug), "missing required shot slug {slug}");
        }

        let plan_items: BTreeSet<u8> = shots.iter().map(|s| s.plan_item).collect();
        let expected_items: BTreeSet<u8> = (1..=14).collect();
        assert_eq!(plan_items, expected_items);

        for shot in &shots {
            match shot.format {
                MediaFormat::WebpStill => {
                    assert_eq!(shot.plan_item, 1);
                    assert_eq!(shot.frame_count(NATIVE_FPS, None), 1);
                }
                MediaFormat::Mp4AndPoster { duration_secs } => {
                    assert!(
                        (6..=12).contains(&duration_secs),
                        "{}: duration {duration_secs}s outside §1 rule 5 (6-12s)",
                        shot.slug
                    );
                    assert_eq!(
                        shot.frame_count(NATIVE_FPS, None),
                        duration_secs * NATIVE_FPS
                    );
                }
            }
        }
    }

    #[test]
    fn aspect_ratio_and_codec_gate_enforces_native_16_10_h264_muted() -> Result<()> {
        let valid_mp4 = MediaProbe {
            width: 1600,
            height: 1000,
            codec_name: "h264".into(),
            pix_fmt: "yuv420p".into(),
            audio_streams: 0,
            duration_secs: Some(8.0),
        };
        validate_media("parametric-pcb", true, &valid_mp4, 1600, 1000)?;

        let valid_webp = MediaProbe {
            width: 1600,
            height: 1000,
            codec_name: "webp".into(),
            pix_fmt: "yuva420p".into(),
            audio_streams: 0,
            duration_secs: None,
        };
        validate_media("view-3d", false, &valid_webp, 1600, 1000)?;

        // Reject 16:9 1920x1080 capture (anti-cropping rule).
        let wrong_aspect = MediaProbe {
            width: 1920,
            height: 1080,
            ..valid_mp4.clone()
        };
        assert!(validate_media("bad-aspect", true, &wrong_aspect, 1600, 1000).is_err());

        // Reject scaled 16:10 that does not match requested native 1600x1000.
        let wrong_res = MediaProbe {
            width: 1440,
            height: 900,
            ..valid_mp4.clone()
        };
        assert!(validate_media("wrong-res", true, &wrong_res, 1600, 1000).is_err());

        // Reject non-yuv420p, non-h264, or unmuted audio streams.
        let bad_pix = MediaProbe {
            pix_fmt: "yuv444p".into(),
            ..valid_mp4.clone()
        };
        assert!(validate_media("bad-pix", true, &bad_pix, 1600, 1000).is_err());

        let with_audio = MediaProbe {
            audio_streams: 1,
            ..valid_mp4.clone()
        };
        assert!(validate_media("with-audio", true, &with_audio, 1600, 1000).is_err());

        let bad_codec = MediaProbe {
            codec_name: "vp9".into(),
            ..valid_mp4
        };
        assert!(validate_media("bad-codec", true, &bad_codec, 1600, 1000).is_err());

        // Zero-error gate.
        validate_zero_errors("clean", 0)?;
        assert!(validate_zero_errors("dirty", 3).is_err());
        Ok(())
    }

    #[test]
    fn cli_options_and_shot_selector_parse_correctly() -> Result<()> {
        let all = manifest();
        let args: Vec<String> = [
            "--shot",
            "view-toggle,visual-3d-review",
            "--out",
            "/tmp/out",
            "--contact-sheet-only",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let opts = Options::parse(&args, PathBuf::from("default"))?;
        assert_eq!(opts.out_dir, PathBuf::from("/tmp/out"));
        assert!(opts.contact_sheet_only);

        let picked = select_shots(&opts.shots, &all)?;
        let slugs: Vec<&str> = picked.iter().map(|s| s.slug).collect();
        assert_eq!(
            slugs,
            vec![
                "view-2d",
                "view-floorplan",
                "view-3d",
                "view-peel",
                "visual-3d-review"
            ]
        );

        assert!(select_shots(&["does-not-exist".to_owned()], &all).is_err());
        Ok(())
    }

    #[test]
    fn contact_sheet_filter_and_dimensions_build_valid_3_column_grid() -> Result<()> {
        assert_eq!(contact_sheet_dimensions(1), (1440, 300));
        assert_eq!(contact_sheet_dimensions(4), (1440, 1200));

        let rows = vec![
            ContactRow {
                slug: "view-3d".into(),
                left_label: "view-3d t=0.0s".into(),
                mid_label: "view-3d mid".into(),
                right_label: "view-3d end".into(),
                left_frame: PathBuf::from("/tmp/a.png"),
                mid_frame: PathBuf::from("/tmp/b.png"),
                right_frame: PathBuf::from("/tmp/c.png"),
            },
            ContactRow {
                slug: "visual-3d-review".into(),
                left_label: "visual-3d-review t=0.0s".into(),
                mid_label: "visual-3d-review t=5.0s".into(),
                right_label: "visual-3d-review t=9.9s".into(),
                left_frame: PathBuf::from("/tmp/d.png"),
                mid_frame: PathBuf::from("/tmp/e.png"),
                right_frame: PathBuf::from("/tmp/f.png"),
            },
        ];
        let filter = build_contact_sheet_filter(&rows, None);
        assert!(filter.contains("xstack=inputs=6:layout=0_0|480_0|960_0|0_300|480_300|960_300"));
        assert!(filter.contains("scale=480:300:flags=lanczos"));

        // Verify ffprobe JSON parser.
        let sample = serde_json::json!({
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "h264",
                    "width": 1600,
                    "height": 1000,
                    "pix_fmt": "yuv420p"
                }
            ],
            "format": { "duration": "8.000000" }
        });
        let probe = parse_ffprobe_json(&sample)?;
        assert_eq!(probe.width, 1600);
        assert_eq!(probe.height, 1000);
        assert_eq!(probe.audio_streams, 0);
        assert_eq!(probe.duration_secs, Some(8.0));
        Ok(())
    }
}
