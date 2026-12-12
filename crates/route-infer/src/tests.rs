//! Crate tests: the `Project` adapter on a real example, contract 1 and 2
//! models of different pitch and tile size loaded from `model.json` only,
//! hot reload on file change, and field conversion.
use std::path::{Path, PathBuf};

use sparksmith_core::Engine;
use sparksmith_core::ids::Id;
use sparksmith_core::layout::autoroute::{PortalPriorBackend, PriorTuningConfig};
use sparksmith_core::layout::route_space::RouteSpace;
use sparksmith_core::model::Project;

use crate::adapter::{board_of, layer_slots};
use crate::backend::{HotSwapPriorBackend, resolve_model_dir, to_field};
use crate::board::semantics::{NetRole, PinClass};
use crate::engine::graph::random_weights;
use crate::engine::{Architecture, Manifest, NetPrior};
use crate::raster::{Prepared, Spec, ZoneMode, render};

type Fallible<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

fn small_arch() -> Architecture {
    Architecture::unet(8, &[1, 2], 1, 16, 2, 1, 16, 2)
}

/// Write a random-weight model folder: contract, pitch, tile and context
/// sizes all live in `model.json`, nothing in code.
fn write_model(
    dir: &Path,
    contract: u32,
    pitch_mm: f64,
    tile_px: usize,
    context_px: usize,
    seed: u64,
) -> Fallible {
    std::fs::create_dir_all(dir)?;
    let arch = small_arch().for_contract(contract)?;
    let w = random_weights(&arch, tile_px, context_px, seed)?;
    let bytes: Vec<(String, Vec<usize>, Vec<u8>)> = w
        .iter()
        .map(|(k, (s, d))| {
            (
                k.clone(),
                s.clone(),
                d.iter().flat_map(|v| v.to_le_bytes()).collect(),
            )
        })
        .collect();
    let views: Vec<(String, safetensors::tensor::TensorView<'_>)> = bytes
        .iter()
        .filter_map(|(k, s, d)| {
            safetensors::tensor::TensorView::new(safetensors::Dtype::F32, s.clone(), d)
                .ok()
                .map(|v| (k.clone(), v))
        })
        .collect();
    let st = safetensors::serialize(views, &None)?;
    std::fs::write(dir.join("model.safetensors"), &st)?;
    let mut m = Manifest::synthetic(arch, tile_px, context_px);
    m.input.pitch_mm = pitch_mm;
    use sha2::Digest;
    m.weights.sha256 = sha2::Sha256::digest(&st)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut v = serde_json::to_value(&m)?;
    v["routing"] = serde_json::json!({ "strength": 0.8, "margin_mm": 2.0 });
    std::fs::write(dir.join("model.json"), serde_json::to_string_pretty(&v)?)?;
    Ok(())
}

fn demo() -> Fallible<Project> {
    Ok(Engine::demo()?.project().clone())
}

fn esp32() -> Fallible<Project> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/esp32-s31-devboard/esp32-s31-devboard.sparksmith");
    Ok(Engine::from_file(sparksmith_io::read_project(&path)?)?
        .project()
        .clone())
}

/// Two short signal nets of `p` (pads close together keep the CPU reference quick).
fn short_nets(p: &Project, n: usize) -> Vec<Id> {
    let pads = sparksmith_core::layout::pads(p);
    let mut spans: Vec<(f64, Id)> = p
        .nets
        .iter()
        .filter_map(|net| {
            let pts: Vec<[f64; 2]> = pads
                .iter()
                .filter(|q| q.net == net.id)
                .map(|q| q.position)
                .collect();
            if pts.len() < 2 {
                return None;
            }
            let (mut lo, mut hi) = (pts[0], pts[0]);
            for q in &pts {
                lo = [lo[0].min(q[0]), lo[1].min(q[1])];
                hi = [hi[0].max(q[0]), hi[1].max(q[1])];
            }
            Some(((hi[0] - lo[0]) + (hi[1] - lo[1]), net.id))
        })
        .collect();
    spans.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
    spans.into_iter().map(|(_, id)| id).take(n).collect()
}

fn tmp(name: &str) -> Fallible<tempfile::TempDir> {
    Ok(tempfile::Builder::new().prefix(name).tempdir()?)
}

#[test]
fn adapter_reads_every_contract_v2_input_from_the_esp32_board() -> Fallible {
    let p = esp32()?;
    let a = board_of(&p).ok_or("esp32 board has <= 4 copper layers")?;
    let b = &a.board;
    let slots = layer_slots(&p).ok_or("slots")?;
    assert_eq!(b.layer_present.count_ones() as usize, slots.len());
    assert!(
        b.layer_present & 1 != 0 && b.layer_present & 8 != 0,
        "top and bottom present"
    );
    assert!(!b.outline.is_empty(), "outline");
    assert_eq!(b.nets.len(), p.nets.len() + 1);
    assert!(b.pads.len() >= 50, "pads {}", b.pads.len());
    assert!(
        !b.footprints.is_empty() && b.footprints.iter().any(|f| !f.courtyard.is_empty()),
        "courtyards"
    );
    // Pin classes come from terminal functions.
    let prepared = Prepared::new(b.clone());
    let known = prepared
        .sem
        .pad_class
        .iter()
        .filter(|c| **c != PinClass::Unknown)
        .count();
    assert!(known > 0 && prepared.sem.pin_info, "pin types");
    // Explicit diff pairs from the rules (USB) and roles from names.
    assert_eq!(b.diff_pairs.len(), p.rules.diff_pairs.len());
    assert!(prepared.sem.diff_pairs as usize >= b.diff_pairs.len());
    assert!(prepared.sem.role.contains(&NetRole::Ground), "a ground net");
    // Planes: drawn fill outlines and plane layers.
    assert_eq!(
        b.zones.len(),
        p.fills
            .iter()
            .filter(|f| layer_slots(&p).is_some_and(|s| s.iter().any(|(l, _)| *l == f.layer)))
            .count()
    );
    assert!(
        b.zones.iter().all(|z| z.fill.is_none()),
        "never the computed fill"
    );
    // Rules: the project's resolved widths, never routed copper.
    let w = p.rules.track_width(None).value;
    assert!(
        b.default_track_width
            .is_some_and(|t| (f64::from(t) * 1e-6 - w).abs() < 1e-6)
    );
    // A v2 inference tile renders with planes and pin channels populated somewhere.
    let gnd = (1..b.nets.len())
        .find(|&i| {
            prepared.sem.role[i] == NetRole::Ground && prepared.net_pads(i as u32).len() >= 2
        })
        .ok_or("gnd")?;
    let sig = (1..b.nets.len())
        .find(|&i| {
            prepared.sem.role[i] != NetRole::Ground && prepared.net_pads(i as u32).len() >= 2
        })
        .ok_or("signal")?;
    let spec = Spec {
        pitch_mm: 0.2,
        tile_px: 128,
        context_px: 64,
        augment: false,
        keep_other_copper: 1.0,
        target_net: Some(b.nets[sig].name.clone()),
        zones: ZoneMode::None,
        inference: true,
        contract: 2,
        ..Spec::default()
    };
    let s = render(&prepared, &spec, 0)?;
    assert_eq!(
        (s.input.len(), s.context.len(), s.cond.len()),
        (37 * 128 * 128, 7 * 64 * 64, 33)
    );
    assert_eq!(s.cond[32], 1.0, "rules known");
    assert_eq!(s.cond[31], 1.0, "pin info known");
    let _ = gnd;
    Ok(())
}

#[test]
fn more_than_four_copper_layers_are_refused() -> Fallible {
    let mut p = demo()?;
    while p.stackup.copper.len() <= 4 {
        let Some(last) = p.stackup.copper.last().cloned() else {
            return Err("no copper".into());
        };
        p.stackup.copper.push(last);
    }
    assert!(board_of(&p).is_none());
    assert!(layer_slots(&p).is_none());
    Ok(())
}

/// Predict with a model folder on the CPU reference and return the batch.
fn predict(
    dir: &Path,
    p: &Project,
    nets: &[Id],
) -> Fallible<(
    HotSwapPriorBackend,
    sparksmith_core::layout::autoroute::PriorBatch,
)> {
    let backend = HotSwapPriorBackend::cpu_for_tests(dir);
    let space = RouteSpace::of(p);
    let tuning = backend.default_tuning().unwrap_or_default();
    let batch = backend.predict_priors(p, &space, nets, &tuning, None)?;
    Ok((backend, batch))
}

#[test]
fn contract_1_and_2_models_of_any_pitch_and_tile_load_from_model_json() -> Fallible {
    let p = demo()?;
    let nets = short_nets(&p, 1);
    assert!(!nets.is_empty());
    for (contract, pitch, tile, ctx) in [
        (2, 0.2, 128, 64),
        (1, 0.2, 128, 64),
        (2, 0.1, 256, 64),
        (1, 0.1, 256, 64),
    ] {
        let dir = tmp("prior-model")?;
        write_model(dir.path(), contract, pitch, tile, ctx, 7)?;
        let (backend, batch) = predict(dir.path(), &p, &nets)?;
        assert_eq!(
            batch.priors.len(),
            nets.len(),
            "contract {contract} {pitch} mm {tile} px"
        );
        assert!(
            batch.backend.contains(&format!("contract {contract}")),
            "{}",
            batch.backend
        );
        assert!(
            batch.backend.contains(&format!("{tile}px @ {pitch} mm")),
            "{}",
            batch.backend
        );
        for prior in &batch.priors {
            assert!(prior.field.is_valid());
            assert!(
                prior.field.pitch_mm >= pitch - 1e-12,
                "the model's pitch, or coarser for a huge region"
            );
            assert!(!prior.field.layers.is_empty());
        }
        // The folder's own `routing` section is the default tuning.
        let t = backend.default_tuning().ok_or("tuning")?;
        assert_eq!((t.strength, t.margin_mm), (0.8, 2.0));
    }
    Ok(())
}

fn touch_later(path: &Path) -> Fallible {
    let f = std::fs::File::options().write(true).open(path)?;
    let later = std::fs::metadata(path)?.modified()? + std::time::Duration::from_secs(2);
    f.set_modified(later)?;
    Ok(())
}

#[test]
fn swapping_the_model_folder_hot_reloads_without_a_restart() -> Fallible {
    let p = demo()?;
    let nets = short_nets(&p, 1);
    let dir = tmp("prior-hot")?;
    write_model(dir.path(), 2, 0.2, 128, 64, 1)?;
    let backend = HotSwapPriorBackend::cpu_for_tests(dir.path());
    let space = RouteSpace::of(&p);
    let t = PriorTuningConfig::default();
    let a = backend.predict_priors(&p, &space, &nets, &t, None)?;
    let again = backend.predict_priors(&p, &space, &nets, &t, None)?;
    assert_eq!(backend.loads(), 1, "unchanged files are not reloaded");
    assert_eq!(a.priors, again.priors, "deterministic");
    // A new checkpoint (contract 1, other weights) dropped into the folder.
    write_model(dir.path(), 1, 0.2, 128, 64, 99)?;
    touch_later(&dir.path().join("model.json"))?;
    let b = backend.predict_priors(&p, &space, &nets, &t, None)?;
    assert_eq!(backend.loads(), 2, "changed files reload");
    assert!(b.backend.contains("contract 1"), "{}", b.backend);
    assert_ne!(a.priors, b.priors);
    // A tuning file appearing changes the folder tuning (and reloads).
    std::fs::write(
        dir.path().join("prior-tuning.json"),
        r#"{"strength": 0.25, "waves": 2}"#,
    )?;
    let _ = backend.predict_priors(&p, &space, &nets, &t, None)?;
    assert_eq!(backend.loads(), 3);
    let ft = backend.default_tuning().ok_or("tuning")?;
    assert_eq!((ft.strength, ft.waves, ft.margin_mm), (0.25, 2, 2.0));
    // A precision change rebuilds the engine.
    let f32t = PriorTuningConfig {
        precision: sparksmith_core::layout::autoroute::PriorPrecision::F32,
        ..t
    };
    let _ = backend.predict_priors(&p, &space, &nets, &f32t, None)?;
    assert_eq!(backend.loads(), 4);
    // A broken model is an error (classical routing), not a panic.
    std::fs::write(dir.path().join("model.json"), "{")?;
    assert!(backend.predict_priors(&p, &space, &nets, &t, None).is_err());
    assert!(backend.error().is_some());
    Ok(())
}

#[test]
fn missing_folder_and_model_names_resolve_cleanly() -> Fallible {
    assert_eq!(resolve_model_dir("none"), None);
    assert_eq!(resolve_model_dir(" NONE "), None);
    assert_eq!(resolve_model_dir(""), None);
    assert_eq!(resolve_model_dir("/x/y"), Some(PathBuf::from("/x/y")));
    let backend = HotSwapPriorBackend::cpu_for_tests("/nonexistent/routing-prior");
    let p = demo()?;
    let space = RouteSpace::of(&p);
    assert!(
        backend
            .predict_priors(&p, &space, &[], &PriorTuningConfig::default(), None)
            .is_err()
    );
    Ok(())
}

#[test]
fn field_conversion_flips_rows_and_sin_and_downsamples() {
    let (h, w) = (2usize, 3usize);
    let n = h * w;
    let mut occ = vec![0f32; 4 * n];
    let mut dir = vec![0f32; 8 * n];
    // Top slot, model row 0 (top), col 1: occupied, direction (cos, sin) = (0, 1).
    occ[1] = 1.0;
    dir[1] = 0.0;
    dir[n + 1] = 1.0;
    let np = NetPrior {
        net: "N".into(),
        origin_mm: (1.0, 2.0),
        pitch_mm: 0.5,
        h,
        w,
        occ,
        dir,
        via: vec![0.0; n],
        layers_present: [true, false, false, true],
        tiles: 1,
    };
    let slots = [
        Some(sparksmith_core::model::CopperLayer::Top),
        None,
        None,
        Some(sparksmith_core::model::CopperLayer::Bottom),
    ];
    let f = to_field(&np, &slots).unwrap_or_else(|| unreachable_field());
    assert_eq!((f.rows, f.cols, f.layers.len()), (2, 3, 2));
    // Project origin: x same, y = -(2 + 2·0.5) = -3.
    assert_eq!(f.origin, [1.0, -3.0]);
    // Model row 0 → project row 1.
    let top = &f.layers[0];
    assert_eq!(top.occ[w + 1], 1000);
    assert_eq!(top.dir[w + 1], [0, -10_000]);
    assert_eq!(top.occ[1], 0);
    // The cell lookup agrees: model (x 1.75, y 2.25) is project (1.75, -2.25).
    assert_eq!(f.cell([1.75, -2.25]), Some(w + 1));
}

fn unreachable_field() -> sparksmith_core::layout::autoroute::PriorField {
    sparksmith_core::layout::autoroute::PriorField {
        origin: [0.0, 0.0],
        pitch_mm: 1.0,
        rows: 0,
        cols: 0,
        layers: Vec::new(),
        via: Vec::new(),
    }
}
