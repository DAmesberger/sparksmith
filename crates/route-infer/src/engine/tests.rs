//! Runtime tests: manifest refusal, weight validation, load round trip, CPU vs
//! GPU agreement, whole-board prior on a board built in code.
use std::sync::Arc;

use crate::board::Board;
use crate::board::model::{NO_FOOTPRINT, Net, Pad, Pt, Shape, Track};
use crate::raster::Prepared;

use crate::engine::cpu::CpuBackend;
use crate::engine::gpu::{GpuBackend, GpuOptions, Precision};
use crate::engine::graph::{WeightMap, random_weights};
use crate::engine::{
    Architecture, InferError, Manifest, Model, PriorOptions, Result, TensorInferBackend, TileInput,
    net_prior,
};

/// A small architecture that exercises every op (2 levels, attention, cross-attention).
fn small_arch() -> Architecture {
    Architecture::unet(8, &[1, 2], 1, 16, 2, 1, 16, 2)
}

fn manifest_json(m: &Manifest) -> serde_json::Value {
    serde_json::to_value(m).unwrap_or_default()
}

#[test]
fn manifest_refuses_unknown_versions() {
    let m = Manifest::synthetic(small_arch(), 32, 16);
    let mut v = manifest_json(&m);
    v["manifest_version"] = 2.into();
    assert_eq!(
        Manifest::parse(&v.to_string()),
        Err(InferError::UnsupportedManifestVersion(2))
    );
    let mut v = manifest_json(&m);
    assert_eq!(v["contract_version"], 2);
    v["contract_version"] = 1.into();
    assert!(
        matches!(
            Manifest::parse(&v.to_string()),
            Err(InferError::ContractMismatch(_))
        ),
        "contract 1 with contract-2 sizes and names"
    );
    let mut v = manifest_json(&m);
    v["contract_version"] = 9.into();
    assert!(matches!(
        Manifest::parse(&v.to_string()),
        Err(InferError::UnsupportedContractVersion { manifest: 9, .. })
    ));
    let mut v = manifest_json(&m);
    v["format"] = "onnx".into();
    assert!(matches!(
        Manifest::parse(&v.to_string()),
        Err(InferError::UnknownFormat(_))
    ));
    let mut v = manifest_json(&m);
    v["folds"] = serde_json::json!(["film_scale_plus_one", "bn_into_conv"]);
    assert_eq!(
        Manifest::parse(&v.to_string()),
        Err(InferError::UnknownFold("bn_into_conv".into()))
    );
    let mut v = manifest_json(&m);
    v["architecture"]["name"] = "dit".into();
    assert_eq!(
        Manifest::parse(&v.to_string()),
        Err(InferError::UnknownArchitecture("dit".into()))
    );
    let mut v = manifest_json(&m);
    v["outputs"]["via"]["start"] = 11.into();
    assert!(matches!(
        Manifest::parse(&v.to_string()),
        Err(InferError::ContractMismatch(_))
    ));
    assert!(matches!(Manifest::parse("{"), Err(InferError::Manifest(_))));
    assert!(Manifest::parse(&manifest_json(&m).to_string()).is_ok());
}

#[test]
fn weights_are_validated() -> Result<()> {
    let a = small_arch();
    let w = random_weights(&a, 32, 16, 1)?;
    let m = Manifest::synthetic(a.clone(), 32, 16);
    assert!(Model::from_parts(m.clone(), w.clone()).is_ok());
    let mut missing = w.clone();
    missing.remove("head.weight");
    assert_eq!(
        Model::from_parts(m.clone(), missing).err(),
        Some(InferError::MissingTensor("head.weight".into()))
    );
    let mut extra = w.clone();
    extra.insert("zzz.weight".into(), (vec![1], vec![0.0]));
    assert_eq!(
        Model::from_parts(m.clone(), extra).err(),
        Some(InferError::UnexpectedTensor("zzz.weight".into()))
    );
    let mut bad: WeightMap = w;
    bad.insert(
        "stem.weight".into(),
        (vec![8, 16, 3, 1], vec![0.0; 8 * 16 * 3]),
    );
    assert!(matches!(
        Model::from_parts(m, bad),
        Err(InferError::TensorShape { .. })
    ));
    Ok(())
}

#[test]
fn load_round_trip_and_sha_check() -> Result<()> {
    let a = small_arch();
    let w = random_weights(&a, 32, 16, 3)?;
    let dir = std::env::temp_dir().join(format!("sparkroute-infer-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| InferError::Io {
        path: dir.display().to_string(),
        detail: e.to_string(),
    })?;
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
    let st =
        safetensors::serialize(views, &None).map_err(|e| InferError::Safetensors(e.to_string()))?;
    let io = |e: std::io::Error| InferError::Io {
        path: "tmp".into(),
        detail: e.to_string(),
    };
    std::fs::write(dir.join("model.safetensors"), &st).map_err(io)?;
    let mut m = Manifest::synthetic(a, 32, 16);
    m.weights.sha256 = super::hex(&<sha2::Sha256 as sha2::Digest>::digest(&st));
    std::fs::write(dir.join("model.json"), manifest_json(&m).to_string()).map_err(io)?;
    let loaded = Model::load(&dir)?;
    let direct = Model::from_parts(m.clone(), w)?;
    assert_eq!(loaded.graph.param_count(), direct.graph.param_count());
    let mut tampered = st.clone();
    if let Some(b) = tampered.last_mut() {
        *b ^= 1;
    }
    std::fs::write(dir.join("model.safetensors"), &tampered).map_err(io)?;
    assert!(matches!(
        Model::load(&dir),
        Err(InferError::Sha256Mismatch { .. })
    ));
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

fn tiles_for(model: &Model, n: usize) -> Vec<(Vec<u8>, Vec<u8>, Vec<f32>)> {
    let (tp, cp) = (model.tile_px(), model.context_px());
    let a = &model.manifest.architecture;
    (0..n)
        .map(|s| {
            let input = (0..a.in_ch * tp * tp)
                .map(|i| {
                    if (i * 2654435761 + s * 7919) % 31 < 4 {
                        255
                    } else {
                        0
                    }
                })
                .collect();
            let context = (0..a.ctx_in * cp * cp)
                .map(|i| if (i * 40503 + s) % 11 < 3 { 255 } else { 0 })
                .collect();
            let mut cond = vec![0f32; a.cond_in];
            for (c, v) in cond.iter_mut().zip([
                1.0,
                0.0,
                0.0,
                1.0,
                0.0,
                0.0,
                0.0,
                1.0,
                0.25,
                0.2,
                0.1,
                1.0 + s as f32,
            ]) {
                *c = v;
            }
            for (k, c) in cond.iter_mut().enumerate().skip(12) {
                *c = ((k + s) % 3) as f32 / 2.0;
            }
            (input, context, cond)
        })
        .collect()
}

#[test]
fn bad_tile_sizes_are_refused() -> Result<()> {
    let model = Arc::new(Model::random(small_arch(), 32, 16, 1)?);
    let cpu = CpuBackend::new(model);
    let r = cpu.infer(&[TileInput {
        input: &[0; 10],
        context: &[0; 7 * 16 * 16],
        cond: &[0.0; 33],
    }]);
    assert!(matches!(r, Err(InferError::BadInput(_))));
    let input = vec![0u8; 37 * 32 * 32];
    let r = cpu.infer(&[TileInput {
        input: &input,
        context: &[0; 7 * 16 * 16],
        cond: &[0.0; 12],
    }]);
    assert!(
        matches!(r, Err(InferError::BadInput(_))),
        "contract-1 cond on a contract-2 model"
    );
    Ok(())
}

#[test]
fn gpu_matches_cpu_reference() -> Result<()> {
    let model = Arc::new(Model::random(small_arch(), 32, 16, 5)?);
    let data = tiles_for(&model, 5);
    let tiles: Vec<TileInput<'_>> = data
        .iter()
        .map(|(i, c, d)| TileInput {
            input: i,
            context: c,
            cond: d,
        })
        .collect();
    let cpu = CpuBackend::new(model.clone()).infer(&tiles)?;
    for p in cpu.iter().flat_map(|o| o.occ().iter().chain(o.via())) {
        assert!((0.0..=1.0).contains(p));
    }
    for precision in [Precision::F32, Precision::Auto] {
        // batch 2 forces chunking and a partial last batch
        let gpu = match GpuBackend::headless(
            model.clone(),
            GpuOptions {
                precision,
                max_batch: 2,
                ..Default::default()
            },
        ) {
            Ok(g) => g,
            Err(InferError::NoAdapter(e)) => {
                eprintln!("skipping GPU check: {e}");
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let out = gpu.infer(&tiles)?;
        let tol = if gpu.is_f16() { 2e-2 } else { 1e-4 };
        for (a, b) in out.iter().zip(&cpu) {
            let m = a
                .occ()
                .iter()
                .chain(a.via())
                .zip(b.occ().iter().chain(b.via()))
                .map(|(x, y)| (x - y).abs())
                .fold(0f32, f32::max);
            assert!(m < tol, "{}: max abs {m}", gpu.describe());
        }
    }
    Ok(())
}

fn mm(v: f64) -> i32 {
    (v * 1e6) as i32
}

fn pt(x: f64, y: f64) -> Pt {
    Pt::new(mm(x), mm(y))
}

/// 30 × 12 mm, 2 layers; net SIG with pads at (3, 6) and (27, 6) and no tracks
/// (unrouted), net GND with a routed track.
fn board() -> Board {
    let mut b = Board::empty();
    b.layer_present = 0b1001;
    b.outline = vec![vec![
        pt(0.0, 0.0),
        pt(30.0, 0.0),
        pt(30.0, 12.0),
        pt(0.0, 12.0),
    ]];
    b.nets.push(Net {
        name: "SIG".into(),
        class: None,
    });
    b.nets.push(Net {
        name: "GND".into(),
        class: None,
    });
    let pad = |net: u32, x: f64, y: f64| Pad {
        footprint: NO_FOOTPRINT,
        name: String::new(),
        net,
        at: pt(x, y),
        layers: 1,
        shapes: vec![Shape::Circle {
            c: pt(x, y),
            r: mm(0.5),
        }],
        drill: None,
        pin_type: Default::default(),
        pin_function: String::new(),
    };
    b.pads = vec![
        pad(1, 3.0, 6.0),
        pad(1, 27.0, 6.0),
        pad(2, 15.0, 2.0),
        pad(2, 15.0, 10.0),
    ];
    b.tracks = vec![Track {
        net: 2,
        layer: 0,
        a: pt(15.0, 2.0),
        b: pt(15.0, 10.0),
        width: mm(0.3),
        arc: false,
    }];
    b
}

#[test]
fn net_prior_covers_the_pad_region() -> Result<()> {
    // tile 64 px at 0.1 mm: the SIG region (24 mm + 2·5 mm margin, clipped to the board) needs several tiles
    let model = Arc::new(Model::random(small_arch(), 64, 32, 2)?);
    let cpu = CpuBackend::new(model);
    let pb = Prepared::new(board());
    let p = net_prior(&cpu, &pb, "SIG", &PriorOptions::default())?;
    // pads span x 2.5..27.5, y 5.5..6.5 mm; +5 mm margin, clipped to the 30 × 12 mm board
    assert!(
        (300..=301).contains(&p.w) && (110..=111).contains(&p.h),
        "region {}x{}",
        p.w,
        p.h
    );
    assert!(
        p.origin_mm.0.abs() < 1e-9 && (p.origin_mm.1 - 0.5).abs() < 1e-9,
        "{:?}",
        p.origin_mm
    );
    assert!(p.tiles >= 6);
    assert_eq!(p.occ.len(), 4 * p.w * p.h);
    assert_eq!(p.dir.len(), 8 * p.w * p.h);
    assert_eq!(p.via.len(), p.w * p.h);
    assert_eq!(p.layers_present, [true, false, false, true]);
    assert!(p.occ.iter().chain(&p.via).all(|v| (0.0..=1.0).contains(v)));
    // blended dir is unit length wherever the layer has any occupancy
    for l in 0..4 {
        for i in 0..p.w * p.h {
            let (c, s) = (
                p.dir[2 * l * p.w * p.h + i],
                p.dir[(2 * l + 1) * p.w * p.h + i],
            );
            let n = (c * c + s * s).sqrt();
            assert!(n < 1.0 + 1e-4, "{n}");
        }
    }
    assert!(matches!(
        net_prior(&cpu, &pb, "NOPE", &PriorOptions::default()),
        Err(InferError::BadNet(_))
    ));
    Ok(())
}

#[test]
fn contract_1_models_still_run() -> Result<()> {
    // A contract-1 export (16/7/12 inputs) keeps working: the prior renders contract-1 tiles for it.
    let arch = small_arch().for_contract(1)?;
    assert_eq!((arch.in_ch, arch.ctx_in, arch.cond_in), (16, 7, 12));
    let m = Manifest::synthetic(arch.clone(), 32, 16);
    assert_eq!(m.contract_version, 1);
    assert!(Manifest::parse(&manifest_json(&m).to_string()).is_ok());
    let model = Arc::new(Model::random(arch, 64, 32, 2)?);
    let cpu = CpuBackend::new(model);
    let p = net_prior(
        &cpu,
        &Prepared::new(board()),
        "SIG",
        &PriorOptions::default(),
    )?;
    assert_eq!(p.layers_present, [true, false, false, true]);
    assert!(p.occ.iter().all(|v| (0.0..=1.0).contains(v)));
    assert!(small_arch().for_contract(3).is_err());
    Ok(())
}

#[test]
#[ignore = "requires external model folder and golden parity.safetensors (set SPARKROUTE_PARITY_MODEL_DIR)"]
fn golden_parity_against_reference() -> Result<()> {
    let Some(model_dir) = std::env::var_os("SPARKROUTE_PARITY_MODEL_DIR")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
    else {
        eprintln!("skipping golden parity: set SPARKROUTE_PARITY_MODEL_DIR");
        return Ok(());
    };
    let data_path = std::env::var_os("SPARKROUTE_PARITY_DATA")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| model_dir.join("golden").join("parity.safetensors"));
    if !model_dir.join("model.json").is_file() || !data_path.is_file() {
        eprintln!(
            "skipping golden parity: missing {} or {}",
            model_dir.display(),
            data_path.display()
        );
        return Ok(());
    }

    let model = Arc::new(Model::load(&model_dir)?);
    let raw = std::fs::read(&data_path).map_err(|e| InferError::Io {
        path: data_path.display().to_string(),
        detail: e.to_string(),
    })?;
    let st = safetensors::SafeTensors::deserialize(&raw)
        .map_err(|e| InferError::Safetensors(e.to_string()))?;
    let tensor = |name: &str| {
        st.tensor(name)
            .map_err(|e| InferError::Safetensors(format!("{name}: {e}")))
    };
    let t_in = tensor("input")?;
    let t_ctx = tensor("context")?;
    let t_cond = tensor("cond")?;
    let t_ref = tensor("torch_out")?;
    let n = t_in.shape().first().copied().unwrap_or(0);
    let (tp, cp) = (model.tile_px(), model.context_px());
    let a = &model.manifest.architecture;
    assert_eq!(t_in.shape(), &[n, a.in_ch, tp, tp]);
    assert_eq!(t_ctx.shape(), &[n, a.ctx_in, cp, cp]);
    assert_eq!(t_cond.shape(), &[n, a.cond_in]);
    assert_eq!(t_ref.shape(), &[n, crate::engine::OUT_CH, tp, tp]);
    assert_eq!(t_in.dtype(), safetensors::Dtype::U8);
    assert_eq!(t_ctx.dtype(), safetensors::Dtype::U8);
    assert_eq!(t_cond.dtype(), safetensors::Dtype::F32);
    assert_eq!(t_ref.dtype(), safetensors::Dtype::F32);

    let to_f32 = |b: &[u8]| -> Vec<f32> {
        b.chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect()
    };
    let cond_all = to_f32(t_cond.data());
    let ref_all = to_f32(t_ref.data());
    let in_per = a.in_ch * tp * tp;
    let ctx_per = a.ctx_in * cp * cp;
    let out_per = crate::engine::OUT_CH * tp * tp;
    let hw = tp * tp;

    let tiles: Vec<TileInput<'_>> = (0..n)
        .map(|i| TileInput {
            input: &t_in.data()[i * in_per..(i + 1) * in_per],
            context: &t_ctx.data()[i * ctx_per..(i + 1) * ctx_per],
            cond: &cond_all[i * a.cond_in..(i + 1) * a.cond_in],
        })
        .collect();

    for (precision, occ_tol, via_tol, dir_tol) in [
        (Precision::F32, 5e-4f32, 5e-4f32, 1e-3f32),
        (Precision::F16, 2e-2f32, 2e-2f32, 0.15f32),
    ] {
        let gpu = match GpuBackend::headless(
            model.clone(),
            GpuOptions {
                precision,
                ..Default::default()
            },
        ) {
            Ok(g) => g,
            Err(InferError::NoAdapter(e)) => {
                eprintln!("skipping golden parity ({precision:?}): {e}");
                continue;
            }
            Err(e) => return Err(e),
        };
        let t0 = std::time::Instant::now();
        let outs = gpu.infer(&tiles)?;
        let wall_ms = t0.elapsed().as_secs_f64() * 1e3;
        assert_eq!(outs.len(), n);
        let (mut occ_max, mut via_max, mut dir_max) = (0f32, 0f32, 0f32);
        for (i, out) in outs.iter().enumerate() {
            let r = &ref_all[i * out_per..(i + 1) * out_per];
            let (r_occ, r_dir, r_via) = (&r[0..4 * hw], &r[4 * hw..12 * hw], &r[12 * hw..13 * hw]);
            for (&a, &b) in out.occ().iter().zip(r_occ) {
                occ_max = occ_max.max((a - b).abs());
            }
            for (&a, &b) in out.via().iter().zip(r_via) {
                via_max = via_max.max((a - b).abs());
            }
            let o_dir = out.dir();
            for slot in 0..4 {
                for px in 0..hw {
                    if r_occ[slot * hw + px] > 0.05 {
                        for k in 0..2 {
                            let idx = (2 * slot + k) * hw + px;
                            dir_max = dir_max.max((o_dir[idx] - r_dir[idx]).abs());
                        }
                    }
                }
            }
        }
        eprintln!(
            "golden parity [{}]: {n} tiles in {wall_ms:.1} ms | occ_max={occ_max:.3e} via_max={via_max:.3e} dir_max(occ>0.05)={dir_max:.3e}",
            gpu.describe()
        );
        assert!(
            occ_max <= occ_tol,
            "{}: occ_max {occ_max:.3e} > {occ_tol:.3e}",
            gpu.describe()
        );
        assert!(
            via_max <= via_tol,
            "{}: via_max {via_max:.3e} > {via_tol:.3e}",
            gpu.describe()
        );
        assert!(
            dir_max <= dir_tol,
            "{}: dir_max {dir_max:.3e} > {dir_tol:.3e}",
            gpu.describe()
        );
    }
    Ok(())
}
