//! The vias and copper layers a net class allows: routing refuses what it
//! does not, and [`findings`] tells what got in by import or a class edit.
//! A class that names a layer the stackup moved or lacks is told too
//! ([`LAYER`]); its list is never changed for it.
use crate::diagnostics::{Error, Finding, FindingCode, Measured, ObjectRef, Result, Unit};
use crate::ids::Id;
use crate::model::{CopperLayer, Project, ViaSpan};
use crate::rules::{ClassLayer, ClassSpan, NetClass};
use std::collections::BTreeMap;

pub const CLASS: &str = FindingCode::BoardViaClass.as_str();
pub const LAYER: &str = FindingCode::BoardClassLayer.as_str();

/// Tracks or nets one finding names.
const NAMED: usize = 16;

fn class(project: &Project, net: Id) -> Option<&NetClass> {
    super::net_class(project, net).and_then(|c| project.rules.class(c))
}

fn vias(n: u32) -> String {
    match n {
        0 => "no vias".into(),
        1 => "1 via".into(),
        n => format!("{n} vias"),
    }
}

fn class_layer_name(layer: ClassLayer) -> String {
    match layer {
        ClassLayer::Top => "Top".to_owned(),
        ClassLayer::Inner(n) => format!("Inner {n}"),
        ClassLayer::Bottom => "Bottom".to_owned(),
    }
}

fn format_layers(layers: &[ClassLayer]) -> String {
    layers
        .iter()
        .copied()
        .map(class_layer_name)
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_spans(spans: &[ClassSpan]) -> String {
    if spans.is_empty() {
        return "none".to_owned();
    }
    spans
        .iter()
        .map(|s| match s {
            ClassSpan::Through => "through",
            ClassSpan::Blind => "blind",
            ClassSpan::Buried => "buried",
            ClassSpan::Microvia => "microvia",
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn via_span_name(span: ViaSpan) -> String {
    match span {
        ViaSpan::Through => "through".to_owned(),
        ViaSpan::Between { from, to } => format!("{}–{}", from.name(), to.name()),
        ViaSpan::Blind {
            start_layer,
            end_layer,
        } => format!("blind {}–{}", start_layer.name(), end_layer.name()),
        ViaSpan::Buried {
            start_layer,
            end_layer,
        } => format!("buried {}–{}", start_layer.name(), end_layer.name()),
        ViaSpan::Microvia {
            start_layer,
            end_layer,
        } => format!("microvia {}–{}", start_layer.name(), end_layer.name()),
    }
}

fn span_allowed(span: ViaSpan, spans: Option<&[ClassSpan]>, layers: &[CopperLayer]) -> bool {
    match spans {
        None => true,
        Some(allowed) => match span {
            ViaSpan::Through => allowed.contains(&ClassSpan::Through),
            ViaSpan::Microvia { .. } => allowed.contains(&ClassSpan::Microvia),
            ViaSpan::Blind { .. } => allowed.contains(&ClassSpan::Blind),
            ViaSpan::Buried { .. } => allowed.contains(&ClassSpan::Buried),
            ViaSpan::Between { .. } => {
                if span.is_blind(layers) {
                    allowed.contains(&ClassSpan::Blind)
                } else if span.is_buried(layers) {
                    allowed.contains(&ClassSpan::Buried)
                } else {
                    allowed.contains(&ClassSpan::Through)
                }
            }
        },
    }
}

/// 1st, 2nd, 3rd, 4th, 11th, 21st.
fn ordinal(n: usize) -> String {
    let end = match (n % 10, n % 100) {
        (1, t) if t != 11 => "st",
        (2, t) if t != 12 => "nd",
        (3, t) if t != 13 => "rd",
        _ => "th",
    };
    format!("{n}{end}")
}

fn refused(project: &Project, net: Id, class: &NetClass, max: u32) -> Error {
    Error::Invalid(format!(
        "Net class {} allows {} on {}",
        class.name,
        vias(max),
        project.net_name(net)
    ))
}

fn refused_span(project: &Project, net: Id, class: &NetClass, span: ViaSpan) -> Error {
    Error::Invalid(format!(
        "Net class {} does not allow {} vias on {}",
        class.name,
        via_span_name(span),
        project.net_name(net)
    ))
}

/// Refuses vias on `net` past what its class allows, where the board had
/// `before` of them before the edit: an edit that leaves no more than there
/// were is never refused for them.
pub(super) fn check_vias(project: &Project, net: Id, before: usize) -> Result<()> {
    let now = project.vias.iter().filter(|v| v.net == net).count();
    if now <= before {
        return Ok(());
    }
    let Some((class, rule)) = class(project, net).and_then(|c| Some((c, c.vias.as_ref()?))) else {
        return Ok(());
    };
    let layers = project.stackup.layers();
    if let Some(bad) = project
        .vias
        .iter()
        .filter(|v| v.net == net)
        .find(|v| !span_allowed(v.span, rule.spans.as_deref(), &layers))
    {
        return Err(refused_span(project, net, class, bad.span));
    }
    if let Some(max) = rule.max
        && now > max as usize
    {
        return Err(refused(project, net, class, max));
    }
    Ok(())
}

/// Refuses copper of `net` on a layer its class does not allow.
pub(super) fn check_layer(project: &Project, net: Id, layer: CopperLayer) -> Result<()> {
    let Some(class) = class(project, net) else {
        return Ok(());
    };
    match &class.layers {
        Some(layers) if !layers.contains(&ClassLayer::from(layer)) => Err(Error::Invalid(format!(
            "Net class {} does not allow {} on {}",
            class.name,
            project.net_name(net),
            layer.name()
        ))),
        _ => Ok(()),
    }
}

/// Whether routing `net` may change to `layer`, through a new via when
/// `via`: what a Route tool asks before it offers the change.
pub fn check_change(project: &Project, net: Id, layer: CopperLayer, via: bool) -> Result<()> {
    check_layer(project, net, layer)?;
    if !via {
        return Ok(());
    }
    let Some((class, rule)) = class(project, net).and_then(|c| Some((c, c.vias.as_ref()?))) else {
        return Ok(());
    };
    let layers = project.stackup.layers();
    let any_span_ok = span_allowed(ViaSpan::Through, rule.spans.as_deref(), &layers)
        || (project.rules.effective().hdi.allow_microvias
            && rule
                .spans
                .as_deref()
                .is_some_and(|s| s.contains(&ClassSpan::Microvia)))
        || (project.rules.effective().hdi.allow_blind_buried_vias
            && rule
                .spans
                .as_deref()
                .is_some_and(|s| s.contains(&ClassSpan::Blind) || s.contains(&ClassSpan::Buried)));
    if !any_span_ok {
        return Err(refused_span(project, net, class, ViaSpan::Through));
    }
    let Some(max) = rule.max else {
        return Ok(());
    };
    let now = project.vias.iter().filter(|v| v.net == net).count();
    if now < max as usize {
        return Ok(());
    }
    Err(refused(project, net, class, max))
}

pub fn findings(project: &Project) -> Vec<Finding> {
    let rules = &project.rules;
    if rules
        .net_classes
        .iter()
        .all(|c| c.vias.is_none() && c.layers.is_none())
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    layers_named(project, &mut out);
    let mut totals: BTreeMap<Id, usize> = BTreeMap::new();
    for via in &project.vias {
        *totals.entry(via.net).or_default() += 1;
    }
    let mut seen: BTreeMap<Id, usize> = BTreeMap::new();
    let mut classes: BTreeMap<Id, Option<&NetClass>> = BTreeMap::new();
    let layers = project.stackup.layers();
    for via in &project.vias {
        let found = *classes
            .entry(via.net)
            .or_insert_with(|| class(project, via.net));
        let Some((class, rule)) = found.and_then(|c| Some((c, c.vias.as_ref()?))) else {
            continue;
        };
        let n = seen.entry(via.net).or_default();
        *n += 1;
        let net_name = project.net_name(via.net);
        if !span_allowed(via.span, rule.spans.as_deref(), &layers) {
            let allowed_spans = rule.spans.as_deref().map(format_spans).unwrap_or_default();
            out.push(
                Finding::new(
                    FindingCode::BoardViaClass,
                    format!(
                        "Via on {net_name}: net class {} does not allow {} vias; allowed spans: {allowed_spans}",
                        class.name,
                        via_span_name(via.span),
                    ),
                    vec![
                        ObjectRef::Via { id: via.id },
                        ObjectRef::Net { id: via.net },
                    ],
                )
                .measuring([Measured::at_most(*n as f64, 0.0, Unit::Count, 1e-9)]),
            );
            continue;
        }
        let Some(max) = rule.max else {
            continue;
        };
        if *n <= max as usize {
            continue;
        }
        let total = u32::try_from(totals.get(&via.net).copied().unwrap_or(*n)).unwrap_or(u32::MAX);
        let which = if max == 0 {
            String::new()
        } else {
            format!(", this is the {}", ordinal(*n))
        };
        out.push(
            Finding::new(
                FindingCode::BoardViaClass,
                format!(
                    "Via on {net_name}: net class {} allows {}{which}; {net_name} has {}",
                    class.name,
                    vias(max),
                    vias(total),
                ),
                vec![
                    ObjectRef::Via { id: via.id },
                    ObjectRef::Net { id: via.net },
                ],
            )
            .measuring([Measured::at_most(
                *n as f64,
                f64::from(max),
                Unit::Count,
                1e-9,
            )]),
        );
    }
    // Tracks on a layer, by net.
    let mut tracks: BTreeMap<(Id, CopperLayer), Vec<Id>> = BTreeMap::new();
    for track in &project.tracks {
        let found = *classes
            .entry(track.net)
            .or_insert_with(|| class(project, track.net));
        let layer = ClassLayer::from(track.layer);
        if found.is_some_and(|c| c.layers.as_ref().is_some_and(|l| !l.contains(&layer))) {
            tracks
                .entry((track.net, track.layer))
                .or_default()
                .push(track.id);
        }
    }
    for ((net, layer), ids) in tracks {
        let Some(Some(class)) = classes.get(&net) else {
            continue;
        };
        let allowed_layers = class
            .layers
            .as_deref()
            .map(format_layers)
            .unwrap_or_default();
        let mut objects: Vec<ObjectRef> = ids
            .iter()
            .take(NAMED)
            .map(|id| ObjectRef::Track { id: *id })
            .collect();
        objects.push(ObjectRef::Net { id: net });
        out.push(
            Finding::new(
                FindingCode::BoardViaClass,
                format!(
                    "Track on {}: net class {} does not allow {}; allowed layers: {allowed_layers}",
                    project.net_name(net),
                    class.name,
                    layer.name()
                ),
                objects,
            )
            // Accepted for as many tracks as there are.
            .measuring([Measured::at_most(ids.len() as f64, 0.0, Unit::Count, 1e-9)]),
        );
    }
    out
}

/// The layers a class names that a stackup edit moved or the board lacks.
fn layers_named(project: &Project, out: &mut Vec<Finding>) {
    let stack: Vec<ClassLayer> = project
        .stackup
        .layers()
        .into_iter()
        .map(ClassLayer::from)
        .collect();
    for class in &project.rules.net_classes {
        for layer in class.layers.iter().flatten() {
            let what = if !stack.contains(layer) {
                "which the board does not have"
            } else if class.moved_layers.contains(layer) {
                "which the stackup moved"
            } else {
                continue;
            };
            let nets: Vec<ObjectRef> = project
                .nets
                .iter()
                .filter(|n| super::net_class(project, n.id) == Some(class.id))
                .take(NAMED)
                .map(|n| ObjectRef::Net { id: n.id })
                .collect();
            let name = class_layer_name(*layer);
            // A waiver accepts this layer of this class, as it is now.
            let of = format!("net class {}: {name}, {what}", class.id.0);
            out.push(
                Finding::new(
                    FindingCode::BoardClassLayer,
                    format!("Net class {} names {name}, {what}", class.name),
                    if nets.is_empty() {
                        vec![ObjectRef::Board]
                    } else {
                        nets
                    },
                )
                .measuring([Measured::at_most(1.0, 0.0, Unit::Count, 1e-9).of(of)]),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_ordinal_reads_as_spoken() {
        for (n, words) in [
            (1, "1st"),
            (2, "2nd"),
            (3, "3rd"),
            (4, "4th"),
            (11, "11th"),
            (22, "22nd"),
        ] {
            assert_eq!(super::ordinal(n), words);
        }
    }
}
