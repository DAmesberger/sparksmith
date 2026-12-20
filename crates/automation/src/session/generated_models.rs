//! A generated part's 3D model (slice GP2, docs/generator-plugins.md): the
//! part file the module's generation names, found in the generator's
//! bundle or in the project, evaluated through Solidcraft at the
//! generation's values exactly as any part file is, and checked against
//! the generation before `library.generate` stores it: no blocking finding,
//! the bounds the generation's envelope within 10 µm, and every lead
//! contact under a body of a lead material.
use crate::Result;
use sparksmith_core::Engine;
use sparksmith_core::commands::GeneratedModel;
use sparksmith_core::ids::ContentHash;
use sparksmith_core::library::bundle::AssetBytes;
use sparksmith_core::library::model3d::{
    AssetRef, ModelDefinition, ModelFormat, ModelProvenance, Redistribution,
};
use sparksmith_core::library::{Basis, Provenance};
use sparksmith_core::units::Nm;
use sparksmith_generators::abi::v1;
use sparksmith_io::generator_bundle::GeneratorBundle;
use sparksmith_solidcraft::models::part_file::{self, PartValues};

/// How far the part file's bounds may lie from the generation's envelope,
/// and a lead contact outside its lead body, mm.
const TOLERANCE_MM: f64 = 0.01;

fn refused(message: String) -> crate::Error {
    crate::Error::Document(sparksmith_core::Error::Invalid(format!(
        "generated.model: {message}. Nothing was changed."
    )))
}

/// The part file `hash`: from `bundle`, else as a Model the project packs.
/// Its bytes, the Model it becomes (a new one, or the project's), its name
/// and whether the project already packs the bytes.
fn find(
    engine: &Engine,
    hash: ContentHash,
    bundle: Option<&GeneratorBundle>,
) -> Result<(Vec<u8>, ModelDefinition, String, bool)> {
    let library = &engine.project().library;
    let packed = library.assets.iter().find(|a| a.hash == hash);
    let held = library.models.iter().find(|m| {
        m.definition.format == ModelFormat::Solidcraft && m.definition.asset.hash == hash
    });
    if let Some(part) = bundle.and_then(|b| b.part(hash)) {
        let definition = match held {
            Some(m) => m.definition.clone(),
            None => ModelDefinition {
                asset: AssetRef {
                    hash,
                    bytes: u64::try_from(part.bytes.len()).unwrap_or(u64::MAX),
                    media_type: ModelFormat::Solidcraft.media_type().into(),
                    file_name: part
                        .entry
                        .file
                        .rsplit('/')
                        .next()
                        .unwrap_or("part.solidcraft")
                        .to_owned(),
                },
                format: ModelFormat::Solidcraft,
                provenance: ModelProvenance {
                    redistribution: Redistribution::Permitted,
                    record: Provenance {
                        origin: None,
                        basis: Basis::Authored,
                        licence: Some(part.entry.licence.clone()),
                    },
                    ..ModelProvenance::default()
                },
                ..ModelDefinition::default()
            },
        };
        return Ok((
            part.bytes.clone(),
            definition,
            part.entry.title.clone(),
            packed.is_some(),
        ));
    }
    match (held, packed) {
        (Some(model), Some(asset)) => Ok((
            asset.data.as_slice().to_vec(),
            model.definition.clone(),
            model.definition.asset.file_name.clone(),
            true,
        )),
        _ => Err(refused(format!(
            "the generator's part file sha256 {hash} is neither in its bundle nor in this project"
        ))),
    }
}

/// What `library.generate` takes as `model` for `generation`: nothing for
/// a part its generator makes without a body (`Model::NoBody`), else its
/// part file evaluated ([`generated_model`]).
pub(crate) fn model_for(
    engine: &Engine,
    generation: &v1::Generation,
    bundle: Option<&GeneratorBundle>,
) -> Result<Option<GeneratedModel>> {
    if matches!(generation.model, Some(v1::Model::NoBody)) {
        return Ok(None);
    }
    generated_model(engine, generation, bundle).map(Some)
}

/// A lead contact: its package terminal and where it touches, mm.
type Contact = (String, [f64; 2]);

/// `contacts` split for a solder jumper: the contacts that bind lead
/// bodies, and those of each solder tie's later ends (its bead is bound to
/// the first end, the terminals being one net through the tie). Without a
/// solder tie every contact binds.
fn solder_tie_contacts(
    generation: &v1::Generation,
    contacts: Vec<Contact>,
) -> (Vec<Contact>, Vec<Contact>) {
    let Some(component) = &generation.component else {
        return (contacts, Vec::new());
    };
    // Package terminals of each later end of a solder jumper's tie.
    let later: Vec<&str> = component
        .ties
        .iter()
        .filter(|t| matches!(t.form, v1::TieForm::SolderJumper { .. }))
        .flat_map(|t| t.ends.iter().skip(1))
        .flat_map(|end| {
            generation
                .binding
                .iter()
                .filter(move |b| &b.terminal == end)
                .map(|b| b.package_terminal.as_str())
        })
        .collect();
    contacts
        .into_iter()
        .partition(|(key, _)| !later.contains(&key.as_str()))
}

/// The model of `generation` for `library.generate`: its part file
/// evaluated at its values and checked against the generation.
pub(crate) fn generated_model(
    engine: &Engine,
    generation: &v1::Generation,
    bundle: Option<&GeneratorBundle>,
) -> Result<GeneratedModel> {
    let Some(v1::Model::PartFile { asset, values }) = &generation.model else {
        return Err(refused(
            "the generator made no 3D model; a part needs one".into(),
        ));
    };
    let hash = ContentHash::parse(asset)
        .ok_or_else(|| refused(format!("\"{asset}\" is not a SHA-256")))?;
    let (bytes, definition, name, packed) = find(engine, hash, bundle)?;
    let as_is = part_file::evaluate(&bytes, &PartValues::new())?;
    let values = part_file::generator_values(&as_is, values).map_err(refused)?;
    let part = part_file::evaluate(&bytes, &values)?;
    if let Some(refusal) = part.refusal() {
        return Err(refused(format!(
            "its part file at the generator's values: {refusal}"
        )));
    }
    // The bounds against the envelope, centred in x and y on the seating
    // plane. Leads may reach below the seating plane (through-hole posts
    // and wires, which the envelope leaves out): the bottom is the lowest
    // body that is not a lead.
    let geometry = &generation.package.geometry;
    let mm = |v: i64| Nm::new(v).map(Nm::to_mm_f64).unwrap_or(f64::NAN);
    let [l, w, h] = geometry.envelope_nm.map(mm);
    let [mut lo, hi] = part.bounds_mm;
    if let Some(bottom) = part_file::seated_bottom(&part.bodies) {
        lo[2] = lo[2].max(bottom);
    }
    // The envelope is centred, so in x and y it is the smallest centred box
    // that holds the bounds: a part whose sides differ (a DPAK's leads on
    // one side, its flange on the other) reaches the envelope on one side
    // only.
    let reach = |axis: usize| lo[axis].abs().max(hi[axis].abs());
    let off = [
        (reach(0) - l / 2.0).abs(),
        (reach(1) - w / 2.0).abs(),
        lo[2].abs(),
        (hi[2] - h).abs(),
    ]
    .into_iter()
    .fold(0.0, f64::max);
    if off.is_nan() || off > TOLERANCE_MM {
        return Err(refused(format!(
            "its part file at the generator's values spans {lo:?} to {hi:?} mm, not the generation's {l} × {w} × {h} mm envelope"
        )));
    }
    if let Some(max_env) = geometry.max_envelope_nm {
        let [max_l, max_w, max_h] = max_env.map(mm);
        if max_l.is_nan()
            || max_w.is_nan()
            || max_h.is_nan()
            || max_l < l
            || max_w < w
            || max_h < h
        {
            return Err(refused(format!(
                "the generation's maximum clearance envelope {max_l} × {max_w} × {max_h} mm is smaller than its nominal {l} × {w} × {h} mm envelope"
            )));
        }
        if reach(0) > max_l / 2.0 + TOLERANCE_MM
            || reach(1) > max_w / 2.0 + TOLERANCE_MM
            || hi[2] > max_h + TOLERANCE_MM
        {
            return Err(refused(format!(
                "its part file at the generator's values spans {lo:?} to {hi:?} mm, exceeding the generation's {max_l} × {max_w} × {max_h} mm maximum clearance envelope"
            )));
        }
    }
    // Every lead contact under a lead body, each lead body bound to its
    // terminal (slice B2); package terminals are designated by their keys.
    let contacts: Vec<(String, [f64; 2])> = geometry
        .leads
        .iter()
        .map(|lead| (lead.key.clone(), [mm(lead.contact[0]), mm(lead.contact[1])]))
        .collect();
    // A solder jumper's bead joins the lands its tie joins: one body over
    // the contacts of several terminals, by design. Its body binds to the
    // tie's first end; the other ends' contacts must still lie under a lead
    // body, but do not claim it again (BUG-S5-09).
    let (contacts, joined) = solder_tie_contacts(generation, contacts);
    let mut leads = part_file::lead_bodies(&part, &contacts, true).map_err(refused)?;
    part_file::lead_bodies(&part, &joined, true).map_err(refused)?;
    // Lead bodies under no lead contact take the terminal of the land they
    // stand on (a module's ground array: one contact, every pad bound); a
    // body in a hole that lands no terminal (an alignment pin) binds none.
    let lands: Vec<(String, [f64; 2])> = generation
        .footprint
        .pads
        .iter()
        .filter(|p| !p.terminal.is_empty())
        .map(|p| (p.terminal.clone(), [mm(p.at[0]), mm(p.at[1])]))
        .collect();
    for lead in part_file::lead_bodies(&part, &lands, false).map_err(refused)? {
        if !leads.iter().any(|l| l.body == lead.body) {
            leads.push(lead);
        }
    }
    leads.sort_by(|a, b| a.body.cmp(&b.body));
    let mut definition = definition;
    if definition.bounds_nm == ModelDefinition::default().bounds_nm {
        definition.bounds_nm = sparksmith_core::library::model3d::bounds_nm(as_is.bounds_mm)?;
    }
    Ok(GeneratedModel {
        definition,
        name,
        data: (!packed).then(|| AssetBytes::new(bytes)),
        derived: sparksmith_core::library::package_model::PartDerived {
            leads,
            ..part_file::derived(&part)?
        },
        values,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sparksmith_generators::abi::GeneratorRuntime;
    use sparksmith_generators::{Limits, WasmiRuntime};
    use std::path::Path;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn load_bundle(name: &str) -> TestResult<GeneratorBundle> {
        let dir = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../library/generators"));
        Ok(GeneratorBundle::load_from_dir(dir, name)?)
    }

    fn nominal_generation(
        bundle: &GeneratorBundle,
        preset_key: &str,
        overrides: &[(&str, v1::ParamValue)],
    ) -> TestResult<v1::Generation> {
        let runtime = WasmiRuntime::new(Limits::DEFAULT);
        let desc = runtime
            .describe(&bundle.module)
            .map_err(|e| e.to_string())?;
        let mut params = v1::Params::new();
        for p in desc.params() {
            params.insert(p.key.clone(), p.default.clone());
        }
        let preset = desc
            .presets()
            .iter()
            .find(|p| p.key == preset_key)
            .ok_or_else(|| format!("missing preset {preset_key}"))?;
        for (k, v) in &preset.params {
            params.insert(k.clone(), v.clone());
        }
        for (k, v) in overrides {
            params.insert((*k).to_string(), v.clone());
        }
        let req = v1::Request {
            abi: v1::ABI,
            scope: v1::Scope::Package,
            params,
        };
        Ok(runtime
            .generate(&bundle.module, &req)
            .map_err(|e| e.to_string())?
            .generation)
    }

    #[test]
    fn gull_wing_tssop24_and_soic8_with_overall_height_max_pass_solidcraft_model_validation()
    -> TestResult {
        let bundle = load_bundle("gull-wing")?;
        let engine = Engine::default();

        // 1. TSSOP-24: standoff 0.1 mm, body_height 0.9 mm -> nominal 1.0 mm;
        //    overall_height_max 1.2 mm (JEDEC A), body_length_max 7.9 mm.
        let mut tssop = nominal_generation(
            &bundle,
            "gull-wing-tssop-24-4.4",
            &[
                ("standoff", v1::ParamValue::Int(100_000)),
                ("body_height", v1::ParamValue::Int(900_000)),
                ("body_length", v1::ParamValue::Int(7_800_000)),
                ("body_width", v1::ParamValue::Int(4_400_000)),
                ("span", v1::ParamValue::Int(6_400_000)),
            ],
        )?;
        assert_eq!(tssop.package.geometry.envelope_nm[2], 1_000_000);
        tssop.package.geometry.max_envelope_nm = Some([
            7_900_000,
            tssop.package.geometry.envelope_nm[1],
            1_200_000,
        ]);
        let made = generated_model(&engine, &tssop, Some(&bundle))?;
        assert_eq!(made.derived.leads.len(), 24);

        // 2. SOIC-8: standoff 0.18 mm, body_height 1.45 mm -> nominal 1.63 mm;
        //    overall_height_max 1.75 mm (JEDEC A).
        let mut soic = nominal_generation(
            &bundle,
            "gull-wing-soic-8-3.9",
            &[
                ("standoff", v1::ParamValue::Int(180_000)),
                ("body_height", v1::ParamValue::Int(1_450_000)),
            ],
        )?;
        assert_eq!(soic.package.geometry.envelope_nm[2], 1_630_000);
        soic.package.geometry.max_envelope_nm = Some([
            5_000_000,
            soic.package.geometry.envelope_nm[1],
            1_750_000,
        ]);
        let made_soic = generated_model(&engine, &soic, Some(&bundle))?;
        assert_eq!(made_soic.derived.leads.len(), 8);

        // 3. Gull-wing with body_height_max > body_height also passes when nominal matches 3D model.
        let mut with_bh_max = nominal_generation(
            &bundle,
            "gull-wing-soic-8-3.9",
            &[("body_height", v1::ParamValue::Int(1_170_000))],
        )?;
        assert_eq!(with_bh_max.package.geometry.envelope_nm[2], 175_000 + 1_170_000);
        with_bh_max.package.geometry.max_envelope_nm = Some([
            5_400_000,
            with_bh_max.package.geometry.envelope_nm[1],
            175_000 + 1_450_000,
        ]);
        let made_bh = generated_model(&engine, &with_bh_max, Some(&bundle))?;
        assert_eq!(made_bh.derived.leads.len(), 8);

        // 4. Negative controls:
        //    a) max_envelope_nm smaller than nominal / model bounds is refused.
        let mut bad_max = tssop.clone();
        bad_max.package.geometry.max_envelope_nm = Some([
            bad_max.package.geometry.envelope_nm[0],
            bad_max.package.geometry.envelope_nm[1],
            950_000,
        ]);
        let err = generated_model(&engine, &bad_max, Some(&bundle))
            .err()
            .ok_or("expected refusal for undersized max_envelope_nm")?;
        assert!(
            format!("{err:?}").contains("generated.model")
                && err.to_string().contains("smaller than its nominal"),
            "{err:?}"
        );

        //    b) Inflating nominal envelope_nm[2] to max height (old bug) is still refused.
        let mut inflated_nom = tssop;
        inflated_nom.package.geometry.envelope_nm[2] = 1_200_000;
        let err = generated_model(&engine, &inflated_nom, Some(&bundle))
            .err()
            .ok_or("expected refusal for nominal mismatch")?;
        assert!(
            format!("{err:?}").contains("generated.model")
                && err.to_string().contains("not the generation's"),
            "{err:?}"
        );
        Ok(())
    }

    #[test]
    fn tht_and_no_lead_with_body_height_max_pass_solidcraft_model_validation() -> TestResult {
        let engine = Engine::default();

        // 1. THT DIP-8: nominal body_height 3.30 mm + standoff 0.51 mm = 3.81 mm;
        //    body_height_max 4.57 mm -> max_envelope_nm[2] = 5.08 mm.
        let tht_bundle = load_bundle("tht")?;
        let mut dip = nominal_generation(
            &tht_bundle,
            "tht-dip-8-300-mil",
            &[("body_height", v1::ParamValue::Int(3_300_000))],
        )?;
        assert_eq!(dip.package.geometry.envelope_nm[2], 3_810_000);
        dip.package.geometry.max_envelope_nm = Some([
            10_160_000,
            dip.package.geometry.envelope_nm[1],
            5_080_000,
        ]);
        let made_dip = generated_model(&engine, &dip, Some(&tht_bundle))?;
        assert_eq!(made_dip.derived.leads.len(), 8);

        // 2. No-lead QFN-16: nominal body_height 1.17 mm, body_height_max 1.45 mm.
        let no_lead_bundle = load_bundle("no-lead")?;
        let mut qfn = nominal_generation(
            &no_lead_bundle,
            "no-lead-qfn-16-3x3-0.5",
            &[("body_height", v1::ParamValue::Int(1_170_000))],
        )?;
        assert_eq!(qfn.package.geometry.envelope_nm[2], 1_170_000);
        qfn.package.geometry.max_envelope_nm = Some([3_600_000, 3_600_000, 1_450_000]);
        let made_qfn = generated_model(&engine, &qfn, Some(&no_lead_bundle))?;
        let unique_terminals: std::collections::BTreeSet<&str> = made_qfn
            .derived
            .leads
            .iter()
            .map(|l| l.terminal.as_str())
            .collect();
        assert_eq!(unique_terminals.len(), 17);
        Ok(())
    }
}
