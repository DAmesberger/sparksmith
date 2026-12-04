//! A part found in a library, placed as that part: its revision and closure
//! copied into the new project (`library.import`), and its footprint posed
//! on the source footprint by pairing their lands. Nothing is made again;
//! where its copper differs from the file's, `kicad.compare_copper` says
//! so after the build, and the plugin lists it.
use super::lands::{self, Lands, Polarity};
use sparksmith_core::library::Library;
use sparksmith_core::library::import::project_bundle;
use sparksmith_core::units::{Nm, PointNm};
use sparksmith_core::{
    ComponentRef, DefinitionKind, DefinitionRef, Engine, LibraryCommand, Operation, Outcome,
};
use sparksmith_kicad::models::{Generated, PartRequest};

/// `component` of `source` placed for `request`'s footprint: `Ok(Err(why))`
/// when it cannot be (nothing changed).
pub(super) fn place(
    engine: &mut Engine,
    source: &Library,
    component: ComponentRef,
    request: &PartRequest<'_>,
) -> Result<Result<Generated, String>, String> {
    let refuse = |why: String| Ok(Err(why));
    let Some(published) = source.component(component) else {
        return refuse(format!(
            "the library holds no component {} revision {}",
            component.id.0, component.revision.0
        ));
    };
    let Some(binding) = published
        .definition
        .implementations
        .first()
        .and_then(|b| source.binding(*b))
    else {
        return refuse("the library part has no footprint to place".into());
    };
    let Some(footprint) = binding
        .definition
        .footprints
        .first()
        .and_then(|f| source.footprint(*f))
    else {
        return refuse("the library part's binding names no footprint".into());
    };
    let theirs = Lands::new(request.pads, Polarity::of);
    let ours = Lands::new(&footprint.definition.pads, Polarity::of);
    // The bound the preset match holds land centres to (presets.rs:
    // 0.15 mm, or 15% of the smallest centre distance when larger), so a
    // library part is posed exactly as a preset would be.
    let tolerance = ours.tolerance_nm(
        super::presets::CENTRE_FLOOR_NM,
        super::presets::CENTRE_FRACTION,
    );
    let Some(fit) = lands::fit(&theirs, &ours, tolerance) else {
        return refuse("the library part's lands do not pair with the file's".into());
    };
    // A library part's pads are held to the file's by number: a land that
    // pairs only with a land of another number would join the wrong nets.
    if !fit.pairing.is_empty() {
        return refuse(format!(
            "the library part's pads are not numbered as the file's ({})",
            fit.pairing.join(", ")
        ));
    }
    // A pad the board wires may not land on a terminal the part declares
    // not connected: placing it would refuse the whole board's wiring.
    if let Some(why) = wired_to_nc(
        &published.definition,
        &binding.definition,
        &footprint.definition.pads,
        request,
        &fit.pads,
    ) {
        return refuse(why);
    }
    if fit.error_nm > fit.tolerance_nm {
        return refuse(format!(
            "the library part's land centres lie up to {:.3} mm from the file's",
            fit.error_nm / 1e6
        ));
    }
    let turn = fit.placement.rotation_deg()[2];
    let quarter = (turn / 90.0).round();
    if (turn - 90.0 * quarter).abs() > 1e-9 {
        return refuse(
            "the library part's lands fit the file's at other than a quarter turn".into(),
        );
    }
    let [x, y, _] = fit.placement.translation_nm;
    // The project holds the part already (a run's own part, built into
    // the run's project): it is placed as it is, never copied again.
    let (staged, root) = if engine.project().library.component(component).is_some() {
        (engine.fork(), component)
    } else {
        let bundle = project_bundle(
            source,
            DefinitionRef {
                kind: DefinitionKind::Component,
                id: component.id,
                revision: component.revision,
            },
            &published.meta.name,
        )
        .map_err(|e| e.to_string())?;
        let mut staged = engine.fork();
        let outcome = staged
            .apply(
                staged.revision(),
                Operation::Library(LibraryCommand::Import {
                    bundle: Box::new(bundle),
                }),
            )
            .map_err(|e| e.to_string())?;
        let Outcome::Imported { report } = outcome else {
            return Err("library.import imported nothing".into());
        };
        (
            staged,
            ComponentRef::new(report.root.id, report.root.revision),
        )
    };
    let library = &staged.project().library;
    let copied = library
        .component(root)
        .ok_or("the imported component is missing")?;
    let (Some(symbol), Some(binding)) = (
        copied.definition.representations.first().copied(),
        copied.definition.implementations.first().copied(),
    ) else {
        return refuse("the library part has no symbol or no binding".into());
    };
    let footprint = library
        .binding(binding)
        .and_then(|b| b.definition.footprints.first().copied())
        .ok_or("the imported binding names no footprint")?;
    let units = library
        .symbol(symbol)
        .map_or(1, |s| u32::try_from(s.definition.units.len()).unwrap_or(1));
    *engine = staged;
    Ok(Ok(Generated {
        component: root,
        symbol,
        binding,
        footprint,
        turn_deg: 90.0 * quarter.rem_euclid(4.0),
        offset: PointNm::new(
            Nm::new(x.get()).map_err(|e| e.to_string())?,
            Nm::new(y.get()).map_err(|e| e.to_string())?,
        ),
        units,
        reason: format!(
            "The library part {} placed as it is, its lands posed on the file's within {:.3} mm.",
            published.meta.name,
            fit.error_nm / 1e6
        ),
        generator: "library".into(),
    }))
}

/// Why the library part cannot take the file's wiring: a pad the board
/// wires (on any copy) pairs with a pad whose terminal the part declares not
/// connected. Named by the pad, the part's pin and the board's net.
fn wired_to_nc(
    component: &sparksmith_core::library::ComponentDefinition,
    binding: &sparksmith_core::library::BindingDefinition,
    pads: &[sparksmith_core::library::Pad],
    request: &PartRequest<'_>,
    pairs: &[(usize, usize)],
) -> Option<String> {
    use sparksmith_core::library::TerminalClass;
    for &(theirs, ours) in pairs {
        let wired = request
            .nets
            .iter()
            .any(|copy| copy.get(theirs).copied().flatten().is_some());
        if !wired {
            continue;
        }
        let Some(pad) = pads.get(ours) else {
            continue;
        };
        let Some(terminal) = pad.terminal.and_then(|package_terminal| {
            binding
                .mappings
                .iter()
                .find(|m| m.package_terminal == package_terminal)
                .and_then(|m| component.terminals.iter().find(|t| t.id == m.terminal))
        }) else {
            continue;
        };
        if matches!(terminal.class, TerminalClass::DeviceNc) {
            let net = request
                .net_names
                .get(theirs)
                .cloned()
                .flatten()
                .unwrap_or_else(|| "a net".into());
            return Some(format!(
                "the board wires pad {} to {net}, but the library part's pin {} there is not connected",
                pad.number, terminal.name
            ));
        }
    }
    None
}
