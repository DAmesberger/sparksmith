//! Native tests for the rj45 generator.
use super::*;
use sparksmith_generator_sdk::golden;

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<Rj45>(include_str!("../golden.json"))?;
    assert!(checked >= 3);
    Ok(())
}

#[test]
fn all_presets_generate_with_leads_on_lands() -> Result<(), Vec<Problem>> {
    let desc = description();
    assert_eq!(desc.presets().len(), 3);
    for preset in desc.presets() {
        let mut params = v1::Params::new();
        for p in desc.params() {
            params.insert(p.key.clone(), p.default.clone());
        }
        for (k, v) in &preset.params {
            params.insert(k.clone(), v.clone());
        }
        let g = Rj45::generate(&Request {
            abi: v1::ABI,
            scope: Scope::Component,
            params,
        })?;
        for lead in &g.package.geometry.leads {
            let pad = g.footprint.pads.iter().find(|p| p.key == lead.key);
            assert!(pad.is_some(), "{} missing pad {}", preset.key, lead.key);
            if let Some(pad) = pad {
                let b = land::pad_box(pad);
                assert!(
                    (b.min[0]..=b.max[0]).contains(&lead.contact[0])
                        && (b.min[1]..=b.max[1]).contains(&lead.contact[1]),
                    "{} lead {} off pad",
                    preset.key,
                    lead.key
                );
            }
        }
    }
    Ok(())
}

/// The form opens to 2 to 6 visible Primary parameters at the defaults and
/// at every preset; everything else is Advanced or hidden in its mode.
#[test]
fn the_form_opens_to_a_few_primary_parameters() {
    use sparksmith_generator_sdk::v1::{ParamTier, Params};
    let d = sparksmith_generator_sdk::described::<Rj45>();
    let defaults: Params = d
        .params()
        .iter()
        .map(|p| (p.key.clone(), p.default.clone()))
        .collect();
    let mut forms = vec![(String::from("defaults"), defaults.clone())];
    for preset in d.presets() {
        let mut values = defaults.clone();
        values.extend(preset.params.clone());
        forms.push((preset.key.clone(), values));
    }
    for (name, values) in forms {
        let primary: Vec<&str> = d
            .params()
            .iter()
            .filter(|p| p.tier == ParamTier::Primary && p.visible(&values))
            .map(|p| p.key.as_str())
            .collect();
        assert!(
            (2..=6).contains(&primary.len()),
            "{name}: {} primary parameters {primary:?}",
            primary.len()
        );
    }
}

#[test]
fn all_presets_emit_valid_external_rj45_panel_io_port() -> Result<(), String> {
    let desc = description();
    for preset in desc.presets() {
        let mut params = v1::Params::new();
        for p in desc.params() {
            params.insert(p.key.clone(), p.default.clone());
        }
        params.extend(preset.params.clone());
        let g = Rj45::generate(&Request {
            abi: v1::ABI,
            scope: Scope::Component,
            params,
        })
        .map_err(|e| format!("{}: {e:?}", preset.key))?;
        let terminals = g
            .component
            .as_ref()
            .map(|c| c.terminals.as_slice())
            .unwrap_or(&[]);
        assert_eq!(g.package.ports.len(), 1, "{}", preset.key);
        ports::validate_ports(&g.package.ports, terminals)
            .map_err(|e| format!("{}: {e:?}", preset.key))?;
        let port = &g.package.ports[0];
        assert_eq!(port.name, "opening", "{}", preset.key);
        assert!(port.external, "{}", preset.key);
        assert_eq!(port.frame.mating_axis_ppm, ports::NEG_Y, "{}", preset.key);
        assert_eq!(port.frame.index_axis_ppm, ports::POS_X, "{}", preset.key);
        assert_eq!(port.keying, Keying::Polarized, "{}", preset.key);
        assert_eq!(port.contacts.len(), 8, "{}", preset.key);
        assert!(port.keepout.is_some(), "{}", preset.key);
        assert!(
            matches!(
                &port.interface,
                v1::PortInterface::PanelIo {
                    standard,
                    gender: PortGender::Female,
                } if standard == "rj45"
            ),
            "{}",
            preset.key
        );
    }
    Ok(())
}
