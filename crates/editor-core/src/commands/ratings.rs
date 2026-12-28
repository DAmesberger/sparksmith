//! Datasheet specification parsing and application for manufacturer Parts.
//!
//! Parses printed quantities, signed/symmetric values (`±200 mA`, `+200 mA`,
//! `-200 mA`), ranges (`3–30 V`, `4.5–16 V`, `0–70 °C`, `-40 to +85 °C`),
//! compound rate units (`0.3 V/µs`), and condition-dependent specifications
//! (`@ TA = 25 °C`, `@ VIN = 4.3 V`) against the project's typed standard
//! fields, preserving per-fact provenance and capability-vs-limit semantics.
use crate::commands::{PartDatasheet, PrintedRating};
use crate::diagnostics::{Error, Result};
use crate::fields::{
    self, FieldSelection, FieldValue, MAX_SPEC_CONDITIONS, MAX_SPEC_TEXT, QuantityKind, RatedSpec,
    RatingKind, SpecCitation, ValueType,
};
use crate::library::{
    Basis, Bundle, ComponentDefinition, Definition, DraftEdit, PartDefinition, Reference,
    ReferenceKind, drafts, standard_fields, standards,
};
use crate::model::Document;
use crate::quantity;
use std::collections::BTreeSet;
use std::sync::Arc;

/// Split an optional inline `@ condition1, condition2` suffix from a printed
/// value string.
pub fn split_inline_conditions(raw: &str) -> (&str, Vec<String>) {
    let Some((head, tail)) = raw.split_once('@') else {
        return (raw.trim(), Vec::new());
    };
    let conditions = tail
        .split([',', ';'])
        .map(|part| part.trim().trim_start_matches('@').trim())
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    (head.trim(), conditions)
}

/// Replace `from` with `to` whenever `from` is not immediately followed by an
/// ASCII alphabetic character, so SI-prefixed tokens like `kOhm` or `mVdc`
/// normalize cleanly without corrupting longer words.
fn replace_unit_token(text: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(idx) = rest.find(from) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx + from.len()..];
        let continues_word = after
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic());
        if continues_word {
            out.push_str(from);
        } else {
            out.push_str(to);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Normalize printed datasheet unit notations to the canonical symbols of
/// `kind` (Unicode minus, Celsius spacing, AC/DC/RMS/peak voltage and current
/// suffixes, frequency/resistance case variants, and compound slash units such
/// as `V/µs` -> `V·µs⁻¹` when the quantity kind defines the reciprocal symbol).
fn normalize_unit_text(text: &str, kind: &QuantityKind) -> String {
    let mut normalized = text.trim().replace('\u{2212}', "-");
    if kind.units.resolve("°C").is_some() {
        normalized = normalized
            .replace("° C", "°C")
            .replace("ºC", "°C")
            .replace("º C", "°C")
            .replace("deg C", "°C");
    }
    if kind.units.resolve("V").is_some() {
        for from in ["Vrms", "VRMS", "Vdc", "VDC", "Vac", "VAC", "Vpk"] {
            normalized = replace_unit_token(&normalized, from, "V");
        }
    }
    if kind.units.resolve("A").is_some() {
        for from in ["Arms", "ARMS", "Adc", "ADC", "Aac", "AAC"] {
            normalized = replace_unit_token(&normalized, from, "A");
        }
    }
    for (from, to) in [
        ("KHZ", "kHz"),
        ("Khz", "kHz"),
        ("MHZ", "MHz"),
        ("Mhz", "MHz"),
        ("GHZ", "GHz"),
        ("Ghz", "GHz"),
        ("HZ", "Hz"),
    ] {
        if kind.units.resolve(to).is_some() {
            normalized = replace_unit_token(&normalized, from, to);
        }
    }
    if kind.units.resolve("Ω").is_some() {
        for from in ["OHM", "Ohm", "ohm"] {
            normalized = replace_unit_token(&normalized, from, "Ω");
        }
    }
    if let Some((before, denom)) = normalized.rsplit_once('/') {
        let denom = denom.trim();
        let numer_token = before
            .rsplit(|c: char| c.is_whitespace() || c.is_ascii_digit() || c == '.')
            .next()
            .unwrap_or("");
        if !numer_token.is_empty() && !denom.is_empty() {
            let denom_canonical = denom.replace('\u{3bc}', "µ");
            let candidate = format!("{numer_token}·{denom_canonical}⁻¹");
            if kind.units.resolve(&candidate).is_some() {
                let prefix_len = before.len().saturating_sub(numer_token.len());
                normalized = format!("{}{candidate}", &before[..prefix_len]);
            }
        }
    }
    normalized
}

/// Whether `parsed` carries an explicit base unit symbol or alias from `kind`
/// (refusing unitless numbers and bare SI prefixes like `500` or `500m`).
fn has_explicit_unit(parsed: &quantity::Parsed, kind: &QuantityKind) -> bool {
    parsed.unit.is_some()
        && kind.units.units.iter().any(|u| {
            parsed.suffix.ends_with(&u.symbol)
                || u.aliases.iter().any(|a| parsed.suffix.ends_with(a))
        })
}

/// Parse one printed rating string (without `@ condition` tail) against a
/// standard field's `value_type` and `kind`.
pub fn parse_printed_value(
    raw: &str,
    value_type: &ValueType,
    kind: Option<&QuantityKind>,
) -> Result<FieldValue> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Error::Invalid("rating value cannot be empty".into()));
    }
    match value_type {
        ValueType::Quantity { .. } => {
            let kind_ref =
                kind.ok_or_else(|| Error::Invalid("this field has no quantity kind".into()))?;
            let normalized = normalize_unit_text(trimmed, kind_ref);
            let value = if let Some(rest) = normalized
                .strip_prefix('±')
                .or_else(|| normalized.strip_prefix("+/-"))
            {
                let rest = rest.trim();
                if rest.starts_with(['+', '-', '±']) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ is not a symmetric signed quantity"
                    )));
                }
                let parsed = quantity::parse(rest, &kind_ref.units, &kind_ref.default_unit)?;
                if !has_explicit_unit(&parsed, kind_ref) || parsed.si.is_negative() {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs a non-negative magnitude and explicit unit"
                    )));
                }
                FieldValue::Quantity {
                    si: parsed.si,
                    display_unit: parsed.unit,
                }
            } else {
                let parsed = quantity::parse(&normalized, &kind_ref.units, &kind_ref.default_unit)?;
                if !has_explicit_unit(&parsed, kind_ref) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs an explicit unit"
                    )));
                }
                FieldValue::Quantity {
                    si: parsed.si,
                    display_unit: parsed.unit,
                }
            };
            fields::check_value(&value, value_type, kind)?;
            Ok(value)
        }
        ValueType::Range { .. } => {
            let kind_ref =
                kind.ok_or_else(|| Error::Invalid("this field has no quantity kind".into()))?;
            let normalized = normalize_unit_text(trimmed, kind_ref);
            let value = if let Some(rest) = normalized
                .strip_prefix('±')
                .or_else(|| normalized.strip_prefix("+/-"))
            {
                let rest = rest.trim();
                if rest.starts_with(['+', '-', '±']) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ is not a symmetric signed range"
                    )));
                }
                let parsed = quantity::parse(rest, &kind_ref.units, &kind_ref.default_unit)?;
                if !has_explicit_unit(&parsed, kind_ref) || parsed.si.is_negative() {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs a non-negative magnitude and explicit unit"
                    )));
                }
                FieldValue::Range {
                    min: parsed.si.checked_neg()?,
                    max: parsed.si,
                }
            } else if let Some((low, high)) = fields::split_range_bounds(&normalized) {
                let high_norm = normalize_unit_text(high, kind_ref);
                let low_norm = normalize_unit_text(low, kind_ref);
                let high_parsed =
                    quantity::parse(&high_norm, &kind_ref.units, &kind_ref.default_unit)?;
                if !has_explicit_unit(&high_parsed, kind_ref) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs an explicit unit"
                    )));
                }
                let low_parsed = quantity::parse_in_unit(
                    &low_norm,
                    &kind_ref.units,
                    &kind_ref.default_unit,
                    high_parsed.unit.as_deref(),
                )?;
                if low_parsed.unit.is_some() && !has_explicit_unit(&low_parsed, kind_ref) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs a valid unit on the lower bound"
                    )));
                }
                FieldValue::Range {
                    min: low_parsed.si,
                    max: high_parsed.si,
                }
            } else {
                // Single quantity (explicitly signed like `+200 mA` / `-200 mA`
                // or unsigned positive like `48 mA` / `8 mA`) with an explicit
                // unit, stored as a degenerate range.
                let parsed = quantity::parse(&normalized, &kind_ref.units, &kind_ref.default_unit)?;
                if !has_explicit_unit(&parsed, kind_ref) {
                    return Err(Error::Invalid(format!(
                        "‘{trimmed}’ needs an explicit unit"
                    )));
                }
                FieldValue::Range {
                    min: parsed.si,
                    max: parsed.si,
                }
            };
            fields::check_value(&value, value_type, kind)?;
            Ok(value)
        }
        ValueType::Tolerance { .. } => fields::parse_value(trimmed, value_type, kind),
        _ => Err(Error::Invalid(format!(
            "‘{trimmed}’ cannot be parsed as a datasheet rating for this field type"
        ))),
    }
}

fn condition_key(conditions: &[String]) -> Vec<String> {
    let mut keys: Vec<String> = conditions
        .iter()
        .map(|c| {
            c.trim()
                .trim_start_matches('@')
                .trim()
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .map(|ch| {
                    if matches!(ch, '\u{2212}' | '\u{2013}') {
                        '-'
                    } else {
                        ch
                    }
                })
                .collect::<String>()
                .to_ascii_lowercase()
        })
        .filter(|c| !c.is_empty())
        .collect();
    keys.sort();
    keys.dedup();
    keys
}

fn collect_conditions(explicit: &[String], inline: Vec<String>) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for raw in explicit
        .iter()
        .map(String::as_str)
        .chain(inline.iter().map(String::as_str))
    {
        let cleaned = raw.trim().trim_start_matches('@').trim();
        if cleaned.is_empty() {
            continue;
        }
        if crate::ids::has_private_use(cleaned) {
            return Err(Error::Invalid(
                "operating condition contains an unreadable private-use font character".into(),
            ));
        }
        if cleaned.len() > MAX_SPEC_TEXT || cleaned.chars().any(char::is_control) {
            return Err(Error::Invalid(
                "operating condition must be printable and at most 256 bytes".into(),
            ));
        }
        if !out.iter().any(|existing: &String| existing == cleaned) {
            out.push(cleaned.to_owned());
        }
    }
    if out.len() > MAX_SPEC_CONDITIONS {
        return Err(Error::Limit(format!(
            "a rated specification carries at most {MAX_SPEC_CONDITIONS} operating conditions"
        )));
    }
    Ok(out)
}

fn validate_citation(citation: Option<&SpecCitation>) -> Result<Option<SpecCitation>> {
    let Some(citation) = citation else {
        return Ok(None);
    };
    if citation.is_empty() {
        return Ok(None);
    }
    if citation.page == Some(0) {
        return Err(Error::Invalid("citation page must be positive".into()));
    }
    if citation
        .location
        .as_deref()
        .is_some_and(crate::ids::has_private_use)
        || citation
            .quote
            .as_deref()
            .is_some_and(crate::ids::has_private_use)
    {
        return Err(Error::Invalid(
            "citation location or quote contains an unreadable private-use font character".into(),
        ));
    }
    if !citation.within_bounds() {
        return Err(Error::Invalid(
            "citation location or quote exceeds bounds or contains control or private-use characters".into(),
        ));
    }
    Ok(Some(citation.clone()))
}

fn validate_kind(rating: &PrintedRating) -> Result<Option<RatingKind>> {
    match (rating.field.as_str(), rating.kind) {
        ("Current limit", Some(RatingKind::Capability)) => Err(Error::Invalid(
            "Current limit denotes a protective threshold, not a continuous capability".into(),
        )),
        ("Rated current" | "Output current", Some(RatingKind::Limit)) => Err(Error::Invalid(
            "Use ‘Current limit’ for a protective limit rather than ‘Rated current’ or ‘Output current’".into(),
        )),
        (_, kind) => Ok(kind),
    }
}

/// Keep existing component field selections (and their defaults) intact.
/// Part ratings belong to the exact order code, never to the generic default.
pub(crate) fn apply_datasheet(
    document: &mut Document,
    part: &mut PartDefinition,
    mut body: ComponentDefinition,
    sheet: &PartDatasheet,
    import_bundle: impl FnOnce(&mut Document, &Bundle) -> Result<()>,
) -> Result<()> {
    if !crate::ids::printable(&sheet.title) || sheet.ratings.len() > fields::MAX_RATED_SPECS {
        return Err(Error::Invalid(
            "Give the datasheet title and at most 64 ratings".into(),
        ));
    }
    let ref_id = if let Some(existing) = part
        .references
        .iter()
        .find(|r| r.kind == ReferenceKind::Datasheet && r.title == sheet.title)
    {
        existing.id
    } else {
        let id = part.next_local;
        part.next_local += 1;
        part.references.push(Reference {
            id,
            kind: ReferenceKind::Datasheet,
            title: sheet.title.clone(),
            url: None,
            document_revision: None,
            asset: None,
            licence: None,
            provenance: Default::default(),
        });
        id
    };
    part.provenance.basis = Basis::FromReference(ref_id);
    if sheet.ratings.is_empty() {
        return Ok(());
    }

    let std_fields = &standards::get()?.fields;
    if sheet
        .ratings
        .iter()
        .any(|r| !std_fields.has_latest(&document.project.library, &r.field))
    {
        import_bundle(document, &standard_fields::bundle()?)?;
    }
    let library = &document.project.library;
    let component = part.component.id;
    let draft = document.drafts.get(component).ok_or_else(|| {
        Error::Invalid("Draft the component before adding datasheet ratings".into())
    })?;
    let mut seen_specs = BTreeSet::new();
    for rating in &sheet.ratings {
        let field = std_fields
            .local(library, &rating.field)
            .ok_or_else(|| Error::Invalid(format!("Unknown standard field ‘{}’", rating.field)))?;
        let view = library
            .field_view(field)
            .ok_or_else(|| Error::NotFound(rating.field.clone()))?;
        let ty = &view.field.definition.value_type;
        let kind = view.kind_body();
        if !rating.meaning.fits(ty) {
            return Err(Error::Invalid(format!(
                "Give ‘{}’ with a comparison meaning that fits its field type",
                rating.field
            )));
        }
        let rating_kind = validate_kind(rating)?;
        let (value_text, inline_conditions) = split_inline_conditions(&rating.value);
        let value = parse_printed_value(value_text, ty, kind).map_err(|_| {
            Error::Invalid(format!(
                "Give ‘{}’ as a typed quantity or range with its unit and comparison",
                rating.field
            ))
        })?;
        let conditions = collect_conditions(&rating.conditions, inline_conditions)?;
        let citation = validate_citation(rating.citation.as_ref())?;
        let cond_key = condition_key(&conditions);
        if !seen_specs.insert((field.id, rating.meaning, cond_key.clone())) {
            return Err(Error::Invalid(format!(
                "Repeated rating ‘{}’ for the same operating conditions",
                rating.field
            )));
        }
        let spec = RatedSpec {
            field,
            value,
            meaning: rating.meaning,
            kind: rating_kind,
            conditions,
            citation,
        };
        if let Some(existing) = part.specs.iter_mut().find(|s| {
            s.field.id == field.id
                && s.meaning == rating.meaning
                && condition_key(&s.conditions) == cond_key
        }) {
            *existing = spec;
        } else {
            part.specs.push(spec);
        }
        if let Some(old) = body.field(field.id) {
            if old.field != field {
                return Err(Error::Invalid(
                    "The component uses a different revision of a rated field".into(),
                ));
            }
        } else {
            body.fields.push(FieldSelection {
                field,
                default: None,
                show_on_symbol: false,
            });
        }
    }
    let edit = DraftEdit {
        id: component,
        meta: draft.meta.clone(),
        definition: Definition::Component(body),
    };
    drafts::edit(Arc::make_mut(&mut document.drafts), vec![edit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::{LibraryCommand, PartDatasheet, PrintedRating};
    use crate::fields::{FieldValue, RatedSpec, RatingKind, SpecCitation, SpecMeaning};
    use crate::functions::{
        Direction, Drive, PinCurrentKind, PinElectrical, PinElectricalFact, SignalKind, SourceSpan,
    };
    use crate::library::pinout::{
        PINOUT_FORMAT, PinNumbers, PinoutAccept, PinoutClass, PinoutDevice, PinoutDocument,
        PinoutFunction, PinoutPin, PinoutReference, PinoutTarget, PinoutVariant, stage,
    };
    use crate::library::{Definition, Drafts, Library, PartDefinition};
    use crate::quantity::UnitOfMeasure;
    use crate::{DefinitionId, Engine, Operation, Outcome};
    use std::collections::BTreeMap;

    fn demo_drafted_component() -> Result<(Engine, DefinitionId)> {
        let mut engine = Engine::demo()?;
        let (id, revision) = engine
            .project()
            .library
            .latest_components()
            .into_iter()
            .find(|c| c.definition.implementations.len() == 1)
            .map(|c| (c.id, c.revision))
            .ok_or_else(|| Error::NotFound("no demo component with one binding".into()))?;
        if engine.drafts().get(id).is_none() {
            engine.apply(
                engine.revision(),
                Operation::Library(LibraryCommand::DraftFrom {
                    revision: crate::ids::ComponentRef::new(id, revision).erased(),
                }),
            )?;
        }
        Ok((engine, id))
    }

    fn draft_part_with_ratings(
        engine: &mut Engine,
        component: DefinitionId,
        manufacturer: &str,
        mpn: &str,
        title: &str,
        ratings: Vec<PrintedRating>,
    ) -> Result<(DefinitionId, PartDefinition)> {
        let Outcome::DraftCreated { id } = engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::DraftPart {
                component,
                manufacturer: manufacturer.into(),
                mpn: mpn.into(),
                binding: None,
                description: None,
                package_code: None,
                datasheet: Some(Box::new(PartDatasheet {
                    title: title.into(),
                    ratings,
                })),
            }),
        )?
        else {
            return Err(Error::Invalid("expected DraftCreated".into()));
        };
        let Definition::Part(part) = &engine
            .drafts()
            .get(id)
            .ok_or_else(|| Error::NotFound("missing Part draft".into()))?
            .definition
        else {
            return Err(Error::Invalid("expected Part definition".into()));
        };
        Ok((id, (**part).clone()))
    }

    fn spec_by_name<'a>(
        engine: &Engine,
        part: &'a PartDefinition,
        name: &str,
    ) -> Option<&'a RatedSpec> {
        part.specs.iter().find(|s| {
            engine
                .project()
                .library
                .field_view(s.field)
                .is_some_and(|v| v.field.meta.name == name)
        })
    }

    #[test]
    fn ap2112k_recovers_nominal_voltage_capability_limit_and_conditions_with_citations()
    -> Result<()> {
        let (mut engine, comp) = demo_drafted_component()?;
        let (part_id, part) = draft_part_with_ratings(
            &mut engine,
            comp,
            "Diodes Incorporated",
            "AP2112K-3.3TRG1",
            "AP2112.pdf",
            vec![
                PrintedRating {
                    field: "Output voltage".into(),
                    value: "3.3 V".into(),
                    meaning: SpecMeaning::ExactNominal,
                    kind: Some(RatingKind::Nominal),
                    conditions: vec!["VIN = 4.3 V".into(), "IOUT = 10 mA".into()],
                    citation: Some(SpecCitation {
                        page: Some(8),
                        location: Some("Electrical Characteristics".into()),
                        quote: Some(
                            "Output Voltage AP2112-3.3 VIN = 4.3V, IOUT = 10mA 3.234 3.3 3.366 V"
                                .into(),
                        ),
                    }),
                },
                PrintedRating {
                    field: "Rated current".into(),
                    value: "600 mA @ VIN = 4.3 V".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::Capability),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(3),
                        location: Some("Recommended Operating Conditions".into()),
                        quote: Some("Output Current 600 mA".into()),
                    }),
                },
                PrintedRating {
                    field: "Current limit".into(),
                    value: "650 mA".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["VIN = 4.3 V".into()],
                    citation: Some(SpecCitation {
                        page: Some(8),
                        location: Some("Electrical Characteristics".into()),
                        quote: Some("Current Limit 650 850 mA".into()),
                    }),
                },
                PrintedRating {
                    field: "Supply voltage".into(),
                    value: "2.5–6 V".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(3),
                        location: Some("Recommended Operating Conditions".into()),
                        quote: Some("Input Voltage 2.5 to 6 V".into()),
                    }),
                },
                PrintedRating {
                    field: "Operating temperature".into(),
                    value: "-40 to +85 °C".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(3),
                        location: Some("Recommended Operating Conditions".into()),
                        quote: Some("Operating Ambient Temperature -40 to +85 °C".into()),
                    }),
                },
            ],
        )?;

        let vout = spec_by_name(&engine, &part, "Output voltage")
            .ok_or_else(|| Error::NotFound("Output voltage".into()))?;
        assert_eq!(vout.meaning, SpecMeaning::ExactNominal);
        assert_eq!(vout.kind, Some(RatingKind::Nominal));
        assert_eq!(vout.conditions, vec!["VIN = 4.3 V", "IOUT = 10 mA"]);
        assert_eq!(vout.citation.as_ref().and_then(|c| c.page), Some(8));
        assert!(matches!(&vout.value, FieldValue::Quantity { si, .. } if si.to_string() == "3.3"));

        let iout = spec_by_name(&engine, &part, "Rated current")
            .ok_or_else(|| Error::NotFound("Rated current".into()))?;
        assert_eq!(iout.meaning, SpecMeaning::MinimumRating);
        assert_eq!(iout.kind, Some(RatingKind::Capability));
        assert_eq!(iout.conditions, vec!["VIN = 4.3 V"]);
        assert_eq!(iout.citation.as_ref().and_then(|c| c.page), Some(3));
        assert!(matches!(&iout.value, FieldValue::Quantity { si, .. } if si.to_string() == "0.6"));

        let ilim = spec_by_name(&engine, &part, "Current limit")
            .ok_or_else(|| Error::NotFound("Current limit".into()))?;
        assert_eq!(ilim.kind, Some(RatingKind::Limit));
        assert!(matches!(&ilim.value, FieldValue::Quantity { si, .. } if si.to_string() == "0.65"));

        let temp = spec_by_name(&engine, &part, "Operating temperature")
            .ok_or_else(|| Error::NotFound("Operating temperature".into()))?;
        assert!(matches!(
            &temp.value,
            FieldValue::Range { min, max } if min.to_string() == "233.15" && max.to_string() == "358.15"
        ));
        let temp_view = engine
            .project()
            .library
            .field_view(temp.field)
            .ok_or_else(|| Error::NotFound("temp view".into()))?;
        assert_eq!(
            fields::display(
                &temp.value,
                &temp_view.field.definition.value_type,
                temp_view.kind_body()
            ),
            "-40 °C .. 85 °C"
        );

        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp, part_id],
                close: true,
            }),
        )?;
        Ok(())
    }

    #[test]
    fn lm358dr_recovers_ranged_supply_ambient_and_typical_gbw_slew_rate() -> Result<()> {
        let (mut engine, comp) = demo_drafted_component()?;
        let (part_id, part) = draft_part_with_ratings(
            &mut engine,
            comp,
            "Texas Instruments",
            "LM358DR",
            "lm358.pdf",
            vec![
                PrintedRating {
                    field: "Supply voltage".into(),
                    value: "3–30 V".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(5),
                        location: Some("Recommended Operating Conditions".into()),
                        quote: Some("Supply voltage 3 30 V".into()),
                    }),
                },
                PrintedRating {
                    field: "Operating temperature".into(),
                    value: "0–70 °C".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(5),
                        location: Some("Recommended Operating Conditions".into()),
                        quote: Some("Operating free-air temperature 0 70 °C".into()),
                    }),
                },
                PrintedRating {
                    field: "Gain-bandwidth product".into(),
                    value: "0.7 MHz".into(),
                    meaning: SpecMeaning::Typical,
                    kind: Some(RatingKind::Typical),
                    conditions: vec!["TA = 25 °C".into()],
                    citation: Some(SpecCitation {
                        page: Some(10),
                        location: Some("Electrical Characteristics".into()),
                        quote: Some("Gain-bandwidth product 0.7 MHz".into()),
                    }),
                },
                PrintedRating {
                    field: "Slew rate".into(),
                    value: "0.3 V/µs".into(),
                    meaning: SpecMeaning::Typical,
                    kind: Some(RatingKind::Typical),
                    conditions: vec!["TA = 25 °C".into()],
                    citation: Some(SpecCitation {
                        page: Some(10),
                        location: Some("Electrical Characteristics".into()),
                        quote: Some("Slew rate 0.3 V/µs".into()),
                    }),
                },
            ],
        )?;

        assert_eq!(part.specs.len(), 4);
        let supply = spec_by_name(&engine, &part, "Supply voltage")
            .ok_or_else(|| Error::NotFound("Supply voltage".into()))?;
        assert!(matches!(
            &supply.value,
            FieldValue::Range { min, max } if min.to_string() == "3" && max.to_string() == "30"
        ));
        let ambient = spec_by_name(&engine, &part, "Operating temperature")
            .ok_or_else(|| Error::NotFound("Operating temperature".into()))?;
        assert!(matches!(
            &ambient.value,
            FieldValue::Range { min, max } if min.to_string() == "273.15" && max.to_string() == "343.15"
        ));
        let gbw = spec_by_name(&engine, &part, "Gain-bandwidth product")
            .ok_or_else(|| Error::NotFound("Gain-bandwidth product".into()))?;
        assert_eq!(gbw.meaning, SpecMeaning::Typical);
        assert!(
            matches!(&gbw.value, FieldValue::Quantity { si, .. } if si.to_string() == "700000")
        );
        let sr = spec_by_name(&engine, &part, "Slew rate")
            .ok_or_else(|| Error::NotFound("Slew rate".into()))?;
        assert_eq!(sr.meaning, SpecMeaning::Typical);
        assert!(matches!(&sr.value, FieldValue::Quantity { si, .. } if si.to_string() == "300000"));

        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp, part_id],
                close: true,
            }),
        )?;
        Ok(())
    }

    #[test]
    fn ne555p_signed_output_current_distinguishes_capability_from_limit_and_keeps_p4_distinct_from_p3()
    -> Result<()> {
        // 1. Pin-level electrical limits cite p4 (§5.3) while pinout cites p3 (Table 4-1).
        let pinout = PinoutDocument {
            format: PINOUT_FORMAT,
            device: PinoutDevice {
                name: "NE555P".into(),
                reference: PinoutReference {
                    title: "TI SLFS022K".into(),
                    document_revision: Some("K".into()),
                    url: None,
                },
            },
            variants: vec![PinoutVariant {
                name: "PDIP-8".into(),
                package_row: None,
                terminal_count: 2,
            }],
            peripherals: Vec::new(),
            pins: vec![
                PinoutPin {
                    row: "r1".into(),
                    number: BTreeMap::from([("PDIP-8".into(), PinNumbers::from("3"))]),
                    name: "OUT".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "OUT".into(),
                        direction: Direction::Output,
                        signal: SignalKind::Digital,
                        drive: Drive::PushPull,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: None,
                        voltage_max_mv: None,
                        current_max_ua: Some(200_000),
                        current_kind: Some(PinCurrentKind::Capability),
                        max_rate_khz: None,
                        min_edge_ps: None,
                        electrical_source: Some(SourceSpan {
                            page: Some(4),
                            table: Some("§5.3".into()),
                        }),
                        electrical_conditions: vec!["VCC = 4.5–16 V".into()],
                        electrical_facts: vec![PinElectricalFact {
                            parameter: "current".into(),
                            value: Some("±200 mA".into()),
                            page: Some(4),
                            location: Some("§5.3".into()),
                            quote: Some("Output current ±200 mA".into()),
                            conditions: vec!["VCC = 4.5–16 V".into()],
                        }],
                    }],
                    default: None,
                    source: Some(SourceSpan {
                        page: Some(3),
                        table: Some("Table 4-1".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
                PinoutPin {
                    row: "r2".into(),
                    number: BTreeMap::from([("PDIP-8".into(), PinNumbers::from("8"))]),
                    name: "VCC".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "VCC".into(),
                        direction: Direction::PowerInput,
                        signal: SignalKind::Power,
                        drive: Drive::None,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: Some(4500),
                        voltage_max_mv: Some(16000),
                        current_max_ua: None,
                        current_kind: None,
                        max_rate_khz: None,
                        min_edge_ps: None,
                        electrical_source: Some(SourceSpan {
                            page: Some(4),
                            table: Some("§5.3".into()),
                        }),
                        electrical_conditions: Vec::new(),
                        electrical_facts: vec![PinElectricalFact {
                            parameter: "voltage".into(),
                            value: Some("4.5–16 V".into()),
                            page: Some(4),
                            location: Some("§5.3".into()),
                            quote: Some("Supply voltage 4.5–16 V".into()),
                            conditions: Vec::new(),
                        }],
                    }],
                    default: None,
                    source: Some(SourceSpan {
                        page: Some(3),
                        table: Some("Table 4-1".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
            ],
            rules: Vec::new(),
        };
        let mut next_id = 500u64;
        let staged = stage(
            &Library::default(),
            &Drafts::default(),
            &PinoutTarget::New {
                name: "NE555P".into(),
                row: None,
            },
            &pinout,
            &PinoutAccept::All,
            &mut || {
                next_id += 1;
                Ok(DefinitionId(next_id))
            },
        )?;
        let Definition::Component(staged_comp) = &staged.drafts[0].definition else {
            return Err(Error::Invalid("expected Component".into()));
        };
        let out_fn = &staged_comp.terminals[0]
            .functions()
            .ok_or_else(|| Error::NotFound("OUT functions".into()))?
            .functions[0];
        assert_eq!(out_fn.source.as_ref().and_then(|s| s.page), Some(3));
        let out_elec = out_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("OUT electrical".into()))?;
        assert_eq!(out_elec.current_max_ua, Some(200_000));
        assert_eq!(out_elec.current_kind, Some(PinCurrentKind::Capability));
        assert!(
            out_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("p. 4") && s.contains("§5.3") && !s.contains("p. 3"))
        );
        assert_eq!(out_elec.facts[0].page, Some(4));

        // 2. Part-level ratings parse ±200 mA cleanly and refuse capability/limit confusion.
        let (mut engine, comp) = demo_drafted_component()?;
        // Reject misclassified capability as Current limit and vice versa.
        assert!(
            draft_part_with_ratings(
                &mut engine,
                comp,
                "Texas Instruments",
                "NE555P",
                "ne555.pdf",
                vec![PrintedRating {
                    field: "Output current".into(),
                    value: "±200 mA".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::Limit),
                    conditions: Vec::new(),
                    citation: None,
                }],
            )
            .is_err()
        );
        assert!(
            draft_part_with_ratings(
                &mut engine,
                comp,
                "Texas Instruments",
                "NE555P",
                "ne555.pdf",
                vec![PrintedRating {
                    field: "Current limit".into(),
                    value: "250 mA".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Capability),
                    conditions: Vec::new(),
                    citation: None,
                }],
            )
            .is_err()
        );

        let (part_id, part) = draft_part_with_ratings(
            &mut engine,
            comp,
            "Texas Instruments",
            "NE555P",
            "ne555.pdf",
            vec![
                PrintedRating {
                    field: "Supply voltage".into(),
                    value: "4.5–16 V".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::OperatingRange),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(4),
                        location: Some("§5.3".into()),
                        quote: Some("Supply voltage 4.5–16 V".into()),
                    }),
                },
                PrintedRating {
                    field: "Output current".into(),
                    value: "±200 mA".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::Capability),
                    conditions: Vec::new(),
                    citation: Some(SpecCitation {
                        page: Some(4),
                        location: Some("§5.3".into()),
                        quote: Some("Output current ±200 mA".into()),
                    }),
                },
            ],
        )?;
        let out_spec = spec_by_name(&engine, &part, "Output current")
            .ok_or_else(|| Error::NotFound("Output current".into()))?;
        assert_eq!(out_spec.kind, Some(RatingKind::Capability));
        assert_eq!(out_spec.citation.as_ref().and_then(|c| c.page), Some(4));
        assert!(matches!(
            &out_spec.value,
            FieldValue::Range { min, max } if min.to_string() == "-0.2" && max.to_string() == "0.2"
        ));

        // Signed unidirectional +200 mA and -200 mA also parse cleanly on Output current.
        let _ctx = standards::Context::fixture()?.enter();
        let std_fields = &standards::get()?.fields;
        let out_field = std_fields
            .local(&engine.project().library, "Output current")
            .ok_or_else(|| Error::NotFound("Output current field".into()))?;
        let out_view = engine
            .project()
            .library
            .field_view(out_field)
            .ok_or_else(|| Error::NotFound("Output current view".into()))?;
        assert!(matches!(
            parse_printed_value("+200 mA", &out_view.field.definition.value_type, out_view.kind_body())?,
            FieldValue::Range { min, max } if min.to_string() == "0.2" && max.to_string() == "0.2"
        ));
        assert!(matches!(
            parse_printed_value("-200 mA", &out_view.field.definition.value_type, out_view.kind_body())?,
            FieldValue::Range { min, max } if min.to_string() == "-0.2" && max.to_string() == "-0.2"
        ));

        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp, part_id],
                close: true,
            }),
        )?;
        Ok(())
    }

    #[test]
    fn pin_electrical_preserves_conditions_and_exact_limits_pages_distinct_from_pin_table()
    -> Result<()> {
        // Covers W25Q128JVSIQ (CLK p65 vs pinout p6, with 3 operating conditions),
        // 74HC595 (limits p4 vs pinout p3), and ESP32-S3-WROOM-1 (supply p27 vs pinout p11).
        let doc = PinoutDocument {
            format: PINOUT_FORMAT,
            device: PinoutDevice {
                name: "ConditionalClockAndSupplyIC".into(),
                reference: PinoutReference {
                    title: "Datasheet Rev F".into(),
                    document_revision: Some("F".into()),
                    url: None,
                },
            },
            variants: vec![PinoutVariant {
                name: "SOIC-8".into(),
                package_row: None,
                terminal_count: 3,
            }],
            peripherals: Vec::new(),
            pins: vec![
                PinoutPin {
                    row: "r1".into(),
                    number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("6"))]),
                    name: "CLK".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "CLK".into(),
                        direction: Direction::Input,
                        signal: SignalKind::Digital,
                        drive: Drive::None,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: None,
                        voltage_max_mv: None,
                        current_max_ua: None,
                        current_kind: None,
                        max_rate_khz: Some(133_000),
                        min_edge_ps: None,
                        electrical_source: None,
                        electrical_conditions: vec!["VCC = 3.0–3.6 V".into()],
                        electrical_facts: vec![
                            PinElectricalFact {
                                parameter: "max_rate".into(),
                                value: Some("133 MHz".into()),
                                page: Some(65),
                                location: Some("§9.6 AC Electrical Characteristics".into()),
                                quote: Some("Clock frequency 133 MHz (3.0V-3.6V)".into()),
                                conditions: vec!["VCC = 3.0–3.6 V".into()],
                            },
                            PinElectricalFact {
                                parameter: "max_rate".into(),
                                value: Some("104 MHz".into()),
                                page: Some(65),
                                location: Some("§9.6 AC Electrical Characteristics".into()),
                                quote: Some("Clock frequency 104 MHz (2.7V-3.0V)".into()),
                                conditions: vec!["VCC = 2.7–3.0 V".into()],
                            },
                            PinElectricalFact {
                                parameter: "max_rate".into(),
                                value: Some("50 MHz".into()),
                                page: Some(65),
                                location: Some("§9.6 AC Electrical Characteristics".into()),
                                quote: Some("Read Data (03h) max 50 MHz".into()),
                                conditions: vec!["Read 03h".into()],
                            },
                        ],
                    }],
                    default: None,
                    source: Some(SourceSpan {
                        page: Some(6),
                        table: Some("§3.3 Pin Description".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
                PinoutPin {
                    row: "r2".into(),
                    number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("1"))]),
                    name: "QA".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "QA".into(),
                        direction: Direction::Output,
                        signal: SignalKind::Digital,
                        drive: Drive::PushPull,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: Some(0),
                        voltage_max_mv: Some(6000),
                        current_max_ua: Some(35_000),
                        current_kind: Some(PinCurrentKind::Capability),
                        max_rate_khz: None,
                        min_edge_ps: None,
                        electrical_source: Some(SourceSpan {
                            page: Some(4),
                            table: Some("§6.3 Recommended Operating Conditions".into()),
                        }),
                        electrical_conditions: Vec::new(),
                        electrical_facts: vec![PinElectricalFact {
                            parameter: "voltage".into(),
                            value: Some("0–6 V".into()),
                            page: Some(4),
                            location: Some("§6.3".into()),
                            quote: Some("Output voltage 0 to VCC".into()),
                            conditions: Vec::new(),
                        }],
                    }],
                    default: None,
                    source: Some(SourceSpan {
                        page: Some(3),
                        table: Some("Pin Functions".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
                PinoutPin {
                    row: "r3".into(),
                    number: BTreeMap::from([("SOIC-8".into(), PinNumbers::from("8"))]),
                    name: "3V3".into(),
                    class: PinoutClass::Electrical,
                    gpio: None,
                    options: Default::default(),
                    polarity: None,
                    clock_edge: None,
                    functions: vec![PinoutFunction {
                        label: "3V3".into(),
                        direction: Direction::PowerInput,
                        signal: SignalKind::Power,
                        drive: Drive::None,
                        output_enable: None,
                        peripheral: None,
                        role: None,
                        mux: None,
                        mux_table: None,
                        voltage_min_mv: Some(3000),
                        voltage_max_mv: Some(3600),
                        current_max_ua: Some(500_000),
                        current_kind: Some(PinCurrentKind::Capability),
                        max_rate_khz: None,
                        min_edge_ps: None,
                        electrical_source: Some(SourceSpan {
                            page: Some(27),
                            table: Some("Table 6-2".into()),
                        }),
                        electrical_conditions: vec!["external supply capacity ≥ 0.5 A".into()],
                        electrical_facts: vec![PinElectricalFact {
                            parameter: "voltage".into(),
                            value: Some("3.0–3.6 V".into()),
                            page: Some(27),
                            location: Some("Table 6-2".into()),
                            quote: Some("VDD 3.0 3.3 3.6 V".into()),
                            conditions: Vec::new(),
                        }],
                    }],
                    default: None,
                    source: Some(SourceSpan {
                        page: Some(11),
                        table: Some("Table 3-1".into()),
                    }),
                    uncertain: false,
                    note: None,
                },
            ],
            rules: Vec::new(),
        };

        let mut next_id = 600u64;
        let staged = stage(
            &Library::default(),
            &Drafts::default(),
            &PinoutTarget::New {
                name: "ConditionalClockAndSupplyIC".into(),
                row: None,
            },
            &doc,
            &PinoutAccept::All,
            &mut || {
                next_id += 1;
                Ok(DefinitionId(next_id))
            },
        )?;
        let Definition::Component(comp) = &staged.drafts[0].definition else {
            return Err(Error::Invalid("expected Component".into()));
        };

        // CLK: pinout on p6, limits on p65 with all 3 conditional breakpoints.
        let clk_fn = &comp.terminals[0]
            .functions()
            .ok_or_else(|| Error::NotFound("CLK".into()))?
            .functions[0];
        assert_eq!(clk_fn.source.as_ref().and_then(|s| s.page), Some(6));
        let clk_elec = clk_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("CLK electrical".into()))?;
        assert_eq!(clk_elec.max_rate_khz, Some(133_000));
        assert!(
            clk_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("p. 65")
                    && s.contains("§9.6")
                    && !s.contains("p. 6,")
                    && !s.ends_with("p. 6"))
        );
        assert_eq!(clk_elec.conditions, vec!["VCC = 3.0–3.6 V"]);
        assert_eq!(clk_elec.facts.len(), 3);
        assert_eq!(clk_elec.facts[0].conditions, vec!["VCC = 3.0–3.6 V"]);
        assert_eq!(clk_elec.facts[1].conditions, vec!["VCC = 2.7–3.0 V"]);
        assert_eq!(clk_elec.facts[2].conditions, vec!["Read 03h"]);

        // QA (74HC595 pattern): pinout on p3, limits on p4.
        let qa_fn = &comp.terminals[1]
            .functions()
            .ok_or_else(|| Error::NotFound("QA".into()))?
            .functions[0];
        assert_eq!(qa_fn.source.as_ref().and_then(|s| s.page), Some(3));
        let qa_elec = qa_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("QA electrical".into()))?;
        assert!(
            qa_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("p. 4") && !s.contains("p. 3"))
        );

        // 3V3 (ESP32-S3-WROOM-1 pattern): pinout on p11, limits on p27.
        let v33_fn = &comp.terminals[2]
            .functions()
            .ok_or_else(|| Error::NotFound("3V3".into()))?
            .functions[0];
        assert_eq!(v33_fn.source.as_ref().and_then(|s| s.page), Some(11));
        let v33_elec = v33_fn
            .electrical
            .as_ref()
            .ok_or_else(|| Error::NotFound("3V3 electrical".into()))?;
        assert!(
            v33_elec
                .source
                .as_deref()
                .is_some_and(|s| s.contains("p. 27")
                    && s.contains("Table 6-2")
                    && !s.contains("p. 11"))
        );
        Ok(())
    }

    #[test]
    fn v032_serialized_part_spec_pin_electrical_and_unit_deserialize_cleanly() -> Result<()> {
        let legacy_part = r#"{
            "next_local": 2,
            "manufacturer": "ExampleCo",
            "mpn": "EX-10K",
            "component": { "id": 10, "revision": 1 },
            "binding": { "id": 11, "revision": 1 },
            "specs": [
                {
                    "field": { "id": 3, "revision": 1 },
                    "value": { "type": "quantity", "value": { "si": "0.6", "display_unit": "mA" } },
                    "meaning": "minimum_rating"
                }
            ],
            "references": [
                {
                    "id": 1,
                    "kind": "datasheet",
                    "title": "EX-10K.pdf",
                    "url": null,
                    "document_revision": null,
                    "licence": null,
                    "provenance": { "origin": null, "basis": { "basis": "authored" }, "licence": null }
                }
            ],
            "offers": [],
            "provenance": { "origin": null, "basis": { "basis": "from_reference", "reference": 1 }, "licence": null }
        }"#;
        let part: PartDefinition = serde_json::from_str(legacy_part)
            .map_err(|e| Error::Invalid(format!("legacy PartDefinition failed: {e}")))?;
        assert_eq!(part.specs.len(), 1);
        assert_eq!(part.specs[0].kind, None);
        assert!(part.specs[0].conditions.is_empty());
        assert_eq!(part.specs[0].citation, None);

        let legacy_elec = r#"{
            "voltage_min_mv": 2700,
            "voltage_max_mv": 3600,
            "max_rate_khz": 133000,
            "source": "Datasheet p. 6"
        }"#;
        let elec: PinElectrical = serde_json::from_str(legacy_elec)
            .map_err(|e| Error::Invalid(format!("legacy PinElectrical failed: {e}")))?;
        assert_eq!(elec.max_rate_khz, Some(133_000));
        assert_eq!(elec.current_kind, None);
        assert!(elec.conditions.is_empty());
        assert!(elec.facts.is_empty());

        let legacy_unit = r#"{
            "symbol": "V",
            "aliases": [],
            "scale": 1.0,
            "si_prefixes": true
        }"#;
        let unit: UnitOfMeasure = serde_json::from_str(legacy_unit)
            .map_err(|e| Error::Invalid(format!("legacy UnitOfMeasure failed: {e}")))?;
        assert_eq!(unit.offset, None);

        let legacy_printed = r#"{
            "field": "Rated current",
            "value": "600 mA",
            "meaning": "minimum_rating"
        }"#;
        let printed: PrintedRating = serde_json::from_str(legacy_printed)
            .map_err(|e| Error::Invalid(format!("legacy PrintedRating failed: {e}")))?;
        assert_eq!(printed.kind, None);
        assert!(printed.conditions.is_empty());
        assert_eq!(printed.citation, None);
        Ok(())
    }

    #[test]
    fn multiple_conditioned_specs_for_same_field_persist_and_publish_while_same_condition_duplicates_fail()
    -> Result<()> {
        let (mut engine, comp) = demo_drafted_component()?;
        let (part_id, part) = draft_part_with_ratings(
            &mut engine,
            comp,
            "Winbond",
            "W25Q128JVSIQ",
            "W25Q128JV.pdf",
            vec![
                PrintedRating {
                    field: "Frequency".into(),
                    value: "133 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["VCC = 3.0–3.6 V".into()],
                    citation: Some(SpecCitation {
                        page: Some(61),
                        location: Some("9.2".into()),
                        quote: Some("FR = 133MHz, fR = 50MHz 3.0 3.6 V".into()),
                    }),
                },
                PrintedRating {
                    field: "Frequency".into(),
                    value: "104 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["VCC = 2.7–3.0 V".into()],
                    citation: Some(SpecCitation {
                        page: Some(61),
                        location: Some("9.2".into()),
                        quote: Some("FR = 104MHz, fR = 50MHz 2.7 3.0 V".into()),
                    }),
                },
            ],
        )?;
        assert_eq!(part.specs.len(), 2);
        assert!(part.specs.iter().any(|s| {
            s.conditions == vec!["VCC = 3.0–3.6 V"]
                && matches!(&s.value, FieldValue::Quantity { si, .. } if si.to_string() == "133000000")
        }));
        assert!(part.specs.iter().any(|s| {
            s.conditions == vec!["VCC = 2.7–3.0 V"]
                && matches!(&s.value, FieldValue::Quantity { si, .. } if si.to_string() == "104000000")
        }));
        // Publishing succeeds without PartSpecDuplicate.
        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp, part_id],
                close: true,
            }),
        )?;

        // Two unconditioned specs for the same field must still be rejected.
        let (mut engine2, comp2) = demo_drafted_component()?;
        let dup_unconditioned = draft_part_with_ratings(
            &mut engine2,
            comp2,
            "Winbond",
            "W25Q128JVSIQ",
            "W25Q128JV.pdf",
            vec![
                PrintedRating {
                    field: "Frequency".into(),
                    value: "133 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: Vec::new(),
                    citation: None,
                },
                PrintedRating {
                    field: "Frequency".into(),
                    value: "104 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: Vec::new(),
                    citation: None,
                },
            ],
        );
        assert!(dup_unconditioned.is_err());

        // Same normalized condition set (only dash/spacing difference) must also be rejected.
        let dup_same_cond = draft_part_with_ratings(
            &mut engine2,
            comp2,
            "Winbond",
            "W25Q128JVSIQ",
            "W25Q128JV.pdf",
            vec![
                PrintedRating {
                    field: "Frequency".into(),
                    value: "133 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["VCC = 3.0–3.6 V".into()],
                    citation: None,
                },
                PrintedRating {
                    field: "Frequency".into(),
                    value: "104 MHz".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["vcc=3.0-3.6v".into()],
                    citation: None,
                },
            ],
        );
        assert!(dup_same_cond.is_err());
        Ok(())
    }

    #[test]
    fn same_field_different_meanings_coexist_while_same_meaning_duplicates_fail() -> Result<()> {
        // Item 6: Quiescent current Typical (or ExactNominal) + MaximumLimit under identical
        // operating conditions must both persist and publish without PartSpecDuplicate.
        for low_meaning in [SpecMeaning::Typical, SpecMeaning::ExactNominal] {
            let (mut engine, comp) = demo_drafted_component()?;
            let (part_id, part) = draft_part_with_ratings(
                &mut engine,
                comp,
                "Texas Instruments",
                "INA226AIDGSR",
                "ina226.pdf",
                vec![
                    PrintedRating {
                        field: "Quiescent current".into(),
                        value: "330 µA".into(),
                        meaning: low_meaning,
                        kind: (low_meaning == SpecMeaning::Typical).then_some(RatingKind::Typical),
                        conditions: vec!["TA = 25 °C".into(), "VS = 3.3 V".into()],
                        citation: Some(SpecCitation {
                            page: Some(6),
                            location: Some("5.5".into()),
                            quote: Some("Quiescent current 330 420 µA".into()),
                        }),
                    },
                    PrintedRating {
                        field: "Quiescent current".into(),
                        value: "420 µA".into(),
                        meaning: SpecMeaning::MaximumLimit,
                        kind: Some(RatingKind::Limit),
                        conditions: vec!["TA = 25 °C".into(), "VS = 3.3 V".into()],
                        citation: Some(SpecCitation {
                            page: Some(6),
                            location: Some("5.5".into()),
                            quote: Some("Quiescent current 330 420 µA".into()),
                        }),
                    },
                ],
            )?;
            assert_eq!(part.specs.len(), 2);
            assert!(part.specs.iter().any(|s| s.meaning == low_meaning));
            assert!(
                part.specs
                    .iter()
                    .any(|s| s.meaning == SpecMeaning::MaximumLimit)
            );
            // Publishing succeeds with zero PartSpecDuplicate findings.
            engine.apply(
                engine.revision(),
                Operation::Library(LibraryCommand::Publish {
                    drafts: vec![comp, part_id],
                    close: true,
                }),
            )?;
        }

        // Negative control: two MaximumLimit ratings for Quiescent current under identical
        // conditions must still be rejected by apply_datasheet AND PartDefinition::findings.
        let (mut engine, comp) = demo_drafted_component()?;
        let dup = draft_part_with_ratings(
            &mut engine,
            comp,
            "Texas Instruments",
            "INA226AIDGSR",
            "ina226.pdf",
            vec![
                PrintedRating {
                    field: "Quiescent current".into(),
                    value: "400 µA".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["TA = 25 °C".into()],
                    citation: None,
                },
                PrintedRating {
                    field: "Quiescent current".into(),
                    value: "420 µA".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec!["ta=25°c".into()],
                    citation: None,
                },
            ],
        );
        assert!(dup.is_err());

        // Also verify PartDefinition::findings directly flags PartSpecDuplicate on same meaning.
        let (mut engine3, comp3) = demo_drafted_component()?;
        let (part_id3, mut part3) = draft_part_with_ratings(
            &mut engine3,
            comp3,
            "Texas Instruments",
            "INA226AIDGSR",
            "ina226.pdf",
            vec![PrintedRating {
                field: "Quiescent current".into(),
                value: "420 µA".into(),
                meaning: SpecMeaning::MaximumLimit,
                kind: Some(RatingKind::Limit),
                conditions: vec!["TA = 25 °C".into()],
                citation: None,
            }],
        )?;
        let second = part3.specs[0].clone();
        part3.specs.push(second);
        let meta3 = engine3
            .drafts()
            .get(part_id3)
            .ok_or_else(|| Error::NotFound("part draft".into()))?
            .meta
            .clone();
        engine3.apply(
            engine3.revision(),
            Operation::Library(LibraryCommand::Edit {
                edits: vec![DraftEdit {
                    id: part_id3,
                    meta: meta3,
                    definition: Definition::Part(Box::new(part3)),
                }],
            }),
        )?;
        let pub_res = engine3.apply(
            engine3.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp3, part_id3],
                close: true,
            }),
        );
        assert!(
            pub_res.is_err(),
            "same (field, meaning, conditions) duplicate must block publish"
        );
        Ok(())
    }

    #[test]
    fn b9_core_rejects_private_use_in_rating_conditions_and_citations() -> Result<()> {
        // 1. PUA U+E123 and U+F0B3 in rating conditions must be rejected specifically for private-use.
        for bad_cond in ["For VR \u{E123} 2.5V", "For VR \u{F0B3} 2.5V"] {
            let (mut engine, comp) = demo_drafted_component()?;
            let err = draft_part_with_ratings(
                &mut engine,
                comp,
                "Microchip",
                "MCP1700T-3302E/TT",
                "mcp1700.pdf",
                vec![PrintedRating {
                    field: "Quiescent current".into(),
                    value: "250 µA".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: vec![bad_cond.into()],
                    citation: None,
                }],
            )
            .err()
            .ok_or_else(|| Error::Invalid(format!("expected PUA rejection for {bad_cond:?}")))?;
            assert!(
                err.to_string().contains("private-use"),
                "expected private-use error for {bad_cond:?}, got: {err}"
            );
        }

        // 2. PUA in citation quote or location must be rejected specifically for private-use.
        let (mut engine, comp) = demo_drafted_component()?;
        let err_quote = draft_part_with_ratings(
            &mut engine,
            comp,
            "Microchip",
            "MCP1700T-3302E/TT",
            "mcp1700.pdf",
            vec![PrintedRating {
                field: "Quiescent current".into(),
                value: "250 µA".into(),
                meaning: SpecMeaning::MaximumLimit,
                kind: Some(RatingKind::Limit),
                conditions: vec!["For VR >= 2.5V".into()],
                citation: Some(SpecCitation {
                    page: Some(3),
                    location: Some("Table 1".into()),
                    quote: Some("For VR \u{F0B3} 2.5V 250 µA".into()),
                }),
            }],
        )
        .err()
        .ok_or_else(|| Error::Invalid("expected PUA rejection in citation quote".into()))?;
        assert!(
            err_quote.to_string().contains("private-use"),
            "expected private-use error for citation quote, got: {err_quote}"
        );

        // 3. Properly mapped Unicode "For VR ≥ 2.5V" must succeed.
        let (mut engine_ok, comp_ok) = demo_drafted_component()?;
        let (_id, part_ok) = draft_part_with_ratings(
            &mut engine_ok,
            comp_ok,
            "Microchip",
            "MCP1700T-3302E/TT",
            "mcp1700.pdf",
            vec![PrintedRating {
                field: "Quiescent current".into(),
                value: "250 µA".into(),
                meaning: SpecMeaning::MaximumLimit,
                kind: Some(RatingKind::Limit),
                conditions: vec!["For VR ≥ 2.5V".into()],
                citation: Some(SpecCitation {
                    page: Some(3),
                    location: Some("Table 1".into()),
                    quote: Some("For VR ≥ 2.5V 250 µA".into()),
                }),
            }],
        )?;
        assert_eq!(part_ok.specs.len(), 1);
        assert_eq!(part_ok.specs[0].conditions, vec!["For VR ≥ 2.5V"]);
        Ok(())
    }

    #[test]
    fn unit_suffix_normalization_unsigned_range_and_rev2_negative_voltages() -> Result<()> {
        let (mut engine, comp) = demo_drafted_component()?;
        let (part_id, part) = draft_part_with_ratings(
            &mut engine,
            comp,
            "Alpha & Omega",
            "AO3401A",
            "AO3401A.pdf",
            vec![
                PrintedRating {
                    field: "Rated voltage".into(),
                    value: "12 Vdc".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: Vec::new(),
                    citation: None,
                },
                PrintedRating {
                    field: "Frequency".into(),
                    value: "1.0 KHZ".into(),
                    meaning: SpecMeaning::Typical,
                    kind: Some(RatingKind::Typical),
                    conditions: Vec::new(),
                    citation: None,
                },
                PrintedRating {
                    field: "Output current".into(),
                    value: "48 mA".into(),
                    meaning: SpecMeaning::MinimumRating,
                    kind: Some(RatingKind::Capability),
                    conditions: Vec::new(),
                    citation: None,
                },
                PrintedRating {
                    field: "Drain-source voltage (VDS)".into(),
                    value: "-20V".into(),
                    meaning: SpecMeaning::MaximumLimit,
                    kind: Some(RatingKind::Limit),
                    conditions: Vec::new(),
                    citation: None,
                },
                PrintedRating {
                    field: "Forward voltage".into(),
                    value: "-0.83 V".into(),
                    meaning: SpecMeaning::Typical,
                    kind: Some(RatingKind::Typical),
                    conditions: Vec::new(),
                    citation: None,
                },
            ],
        )?;

        let vrated = spec_by_name(&engine, &part, "Rated voltage")
            .ok_or_else(|| Error::NotFound("Rated voltage".into()))?;
        assert!(matches!(&vrated.value, FieldValue::Quantity { si, .. } if si.to_string() == "12"));

        let freq = spec_by_name(&engine, &part, "Frequency")
            .ok_or_else(|| Error::NotFound("Frequency".into()))?;
        assert!(matches!(&freq.value, FieldValue::Quantity { si, .. } if si.to_string() == "1000"));

        let iout = spec_by_name(&engine, &part, "Output current")
            .ok_or_else(|| Error::NotFound("Output current".into()))?;
        assert!(matches!(
            &iout.value,
            FieldValue::Range { min, max } if min.to_string() == "0.048" && max.to_string() == "0.048"
        ));

        let vds = spec_by_name(&engine, &part, "Drain-source voltage (VDS)")
            .ok_or_else(|| Error::NotFound("Drain-source voltage (VDS)".into()))?;
        assert_eq!(vds.field.revision, crate::ids::Revision(2));
        assert!(matches!(&vds.value, FieldValue::Quantity { si, .. } if si.to_string() == "-20"));

        let vf = spec_by_name(&engine, &part, "Forward voltage")
            .ok_or_else(|| Error::NotFound("Forward voltage".into()))?;
        assert_eq!(vf.field.revision, crate::ids::Revision(2));
        assert!(matches!(&vf.value, FieldValue::Quantity { si, .. } if si.to_string() == "-0.83"));

        // Bare unitless numbers are still rejected on Range fields.
        let _ctx = standards::Context::fixture()?.enter();
        let std_fields = &standards::get()?.fields;
        let out_field = std_fields
            .local(&engine.project().library, "Output current")
            .ok_or_else(|| Error::NotFound("Output current field".into()))?;
        let out_view = engine
            .project()
            .library
            .field_view(out_field)
            .ok_or_else(|| Error::NotFound("Output current view".into()))?;
        assert!(
            parse_printed_value(
                "48",
                &out_view.field.definition.value_type,
                out_view.kind_body()
            )
            .is_err()
        );

        // Additional normalized unit variants (VAC/Vrms/Vpk/Adc/Arms/MHZ/GHZ/HZ/OHM/Ohm).
        let v_field = std_fields
            .local(&engine.project().library, "Rated voltage")
            .ok_or_else(|| Error::NotFound("Rated voltage field".into()))?;
        let v_view = engine
            .project()
            .library
            .field_view(v_field)
            .ok_or_else(|| Error::NotFound("Rated voltage view".into()))?;
        for (raw, expected) in [
            ("24 VDC", "24"),
            ("120 Vrms", "120"),
            ("240 VAC", "240"),
            ("5 Vpk", "5"),
        ] {
            let parsed =
                parse_printed_value(raw, &v_view.field.definition.value_type, v_view.kind_body())?;
            assert!(
                matches!(&parsed, FieldValue::Quantity { si, .. } if si.to_string() == expected),
                "unexpected parse for {raw}: {parsed:?}"
            );
        }
        let r_field = std_fields
            .local(&engine.project().library, "Resistance")
            .ok_or_else(|| Error::NotFound("Resistance field".into()))?;
        let r_view = engine
            .project()
            .library
            .field_view(r_field)
            .ok_or_else(|| Error::NotFound("Resistance view".into()))?;
        for (raw, expected) in [
            ("100 OHM", "100"),
            ("10 kOhm", "10000"),
            ("4.7 kohm", "4700"),
        ] {
            let parsed =
                parse_printed_value(raw, &r_view.field.definition.value_type, r_view.kind_body())?;
            assert!(
                matches!(&parsed, FieldValue::Quantity { si, .. } if si.to_string() == expected),
                "unexpected parse for {raw}: {parsed:?}"
            );
        }

        engine.apply(
            engine.revision(),
            Operation::Library(LibraryCommand::Publish {
                drafts: vec![comp, part_id],
                close: true,
            }),
        )?;
        Ok(())
    }
}
