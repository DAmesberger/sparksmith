//! [`update`]: the live view's meshed model is made again from what the
//! last one kept; the exact model is built for export and as the test
//! reference, never updated in place.
use super::tests::via_board;
use super::*;

/// A small 4-layer board: the showcase with vias and inner tracks.
fn board() -> Result<Project> {
    via_board(40)
}

/// A body's kind, pick and box.
type BodyBox = (BodyKind, Option<u64>, [f64; 3], [f64; 3]);

/// Each body's kind, pick and box, in model order.
fn bodies(model: &NativeModel) -> Vec<BodyBox> {
    model
        .geometry
        .iter()
        .map(|g| (g.kind, g.item, g.min, g.max))
        .collect()
}

/// The exact model has no in-place update: an edit's exact model is a
/// fresh build of the edited board, whatever changed.
#[test]
fn an_exact_model_is_built_anew_never_updated() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let mut project = board()?;
    let model = build(&project)?;
    if let Some(track) = project.tracks.first_mut() {
        track.width_nm = crate::test_units::nm(track.width_nm.to_mm_f64() + 0.05);
    }
    let (model, how) = update(model, &project, &SourceCache::default(), None)?;
    assert!(matches!(how, Rebuilt::Anew(Some(_))), "{how:?}");
    assert_eq!(model.flat(), Flat::Native);
    let fresh = build(&project)?;
    let (made, expected) = (bodies(&model), bodies(&fresh));
    assert_eq!(made.len(), expected.len());
    for (a, b) in made.iter().zip(&expected) {
        assert_eq!((a.0, a.1), (b.0, b.1));
        let off = (0..3)
            .map(|i| (a.2[i] - b.2[i]).abs().max((a.3[i] - b.3[i]).abs()))
            .fold(0.0, f64::max);
        assert!(off < 1e-9, "{a:?} against {b:?}");
    }
    Ok(())
}

/// A meshed model is made again from what it kept, with no native design
/// of the board, and keeps its way of holding the flat bodies.
#[test]
fn a_meshed_model_is_updated_from_what_it_kept() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let mut project = board()?;
    let sources = SourceCache::default();
    let live = build_flat(&project, &sources, None, Flat::Meshed)?;
    if let Some(via) = project.vias.get_mut(3) {
        let [x, y] = via.position.to_mm_f64();
        via.position = crate::test_units::pt([x + 0.3, y]);
    }
    let (model, how) = update(live, &project, &sources, None)?;
    assert_eq!(how, Rebuilt::InPlace);
    assert_eq!(model.flat(), Flat::Meshed);
    assert!(model.native().is_none() && model.world().is_none());
    Ok(())
}

/// The saved laminate keeps its outline's relationship to the board size:
/// changing `board_width` and `board_depth` in the saved file resizes it.
#[test]
fn the_saved_laminate_follows_the_board_size_parameters() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let project = board()?;
    let model = build(&project)?;
    let temporary = tempfile::tempdir()?;
    let path = temporary
        .path()
        .join("size.solidcraft")
        .to_string_lossy()
        .into_owned();
    model.save(crate::native::files::test_file(&path))?;
    let mut reopened = Native::open(&path)?;
    let [w, d] = project.board_size.to_mm_f64();
    reopened.change_parameters(
        json!({"board_width": format!("{} mm", w + 5.0), "board_depth": format!("{} mm", d + 3.0)}),
    )?;
    let sources = saved_sources(&reopened)?;
    let changed = finish(reopened, sources)?;
    let slabs: Vec<&Geometry> = changed
        .geometry
        .iter()
        .filter(|g| g.kind == BodyKind::Substrate)
        .collect();
    assert_eq!(slabs.len(), 5);
    for slab in slabs {
        assert!((slab.max[0] - (w + 5.0)).abs() < 1e-6, "{:?}", slab.max);
        assert!((slab.max[1] - (d + 3.0)).abs() < 1e-6, "{:?}", slab.max);
        assert!(slab.min[0].abs() < 1e-6 && slab.min[1].abs() < 1e-6);
    }
    Ok(())
}

/// Optional 12 mm tiled native laminate export produces exact volume and
/// bounding-box parity with an untiled native board slab, even with holes
/// straddling tile boundaries.
#[test]
fn tiled_native_slab_matches_untiled_volume_and_bounds() -> Result<()> {
    let _context = crate::looks::test_context().map(|c| c.enter());
    let outline = super::polygon(&[[0.0, 0.0], [24.0, 0.0], [24.0, 24.0], [0.0, 24.0]])
        .ok_or_else(|| Error::Verification("board outline".into()))?;
    let holes = vec![
        Contour::Circle {
            center: [5.0, 5.0],
            radius: 0.4,
        },
        // Straddles x = 12.0
        Contour::Circle {
            center: [12.0, 6.0],
            radius: 0.5,
        },
        // Straddles (12.0, 12.0) corner
        Contour::Circle {
            center: [12.0, 12.0],
            radius: 0.45,
        },
        Contour::Circle {
            center: [19.0, 18.0],
            radius: 0.35,
        },
    ];
    let thickness = 1.6_f64;

    let mut untiled = Native::new("untiled")?;
    untiled.outlined_slab(
        ProfileBody {
            name: "Substrate",
            offset: 0.into(),
            contours: &holes,
            height: thickness.into(),
        },
        &outline,
    )?;
    let untiled_world = untiled.world_state()?;
    let untiled_vol: f64 = untiled_world
        .bodies
        .iter()
        .map(|b| b.measure().map_or(0.0, |m| m.volume))
        .sum();

    let mut tiled = Native::new("tiled")?;
    let names = tiled.tiled_slab(
        ProfileBody {
            name: "Substrate",
            offset: 0.into(),
            contours: &holes,
            height: thickness.into(),
        },
        &outline,
        crate::native::NATIVE_TILE_MM,
    )?;
    assert_eq!(
        names.len(),
        4,
        "24x24 mm on 12 mm grid yields 4 tile bodies"
    );
    let tiled_world = tiled.world_state()?;
    let mut tiled_vol = 0.0_f64;
    let mut lo = [f64::INFINITY; 3];
    let mut hi = [f64::NEG_INFINITY; 3];
    for b in &tiled_world.bodies {
        let m = b
            .measure()
            .map_err(|e| Error::Verification(e.to_string()))?;
        tiled_vol += m.volume;
        lo[0] = lo[0].min(m.bbox.min.x);
        lo[1] = lo[1].min(m.bbox.min.y);
        lo[2] = lo[2].min(m.bbox.min.z);
        hi[0] = hi[0].max(m.bbox.max.x);
        hi[1] = hi[1].max(m.bbox.max.y);
        hi[2] = hi[2].max(m.bbox.max.z);
    }
    assert!(
        (tiled_vol - untiled_vol).abs() <= 1e-2,
        "tiled {tiled_vol} vs untiled {untiled_vol}"
    );
    assert!(lo[0].abs() < 1e-5 && lo[1].abs() < 1e-5 && lo[2].abs() < 1e-5);
    assert!(
        (hi[0] - 24.0).abs() < 1e-5
            && (hi[1] - 24.0).abs() < 1e-5
            && (hi[2] - thickness).abs() < 1e-5
    );
    Ok(())
}
