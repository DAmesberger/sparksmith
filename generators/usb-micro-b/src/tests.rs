//! Native tests for the usb-micro-b generator.
use super::*;
use sparksmith_generator_sdk::golden;

#[test]
fn golden_hashes_match_natively() -> Result<(), String> {
    let checked = golden::check::<UsbMicroB>(include_str!("../golden.json"))?;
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
        let g = UsbMicroB::generate(&Request {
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
